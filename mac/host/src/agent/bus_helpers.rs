// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Out-of-process `guesthouse-bus-helper` lifecycle supervisor for native `guesthouse-vmm`.
//!
//! Spawns zero-entitlement helper processes (`fs-supervisor`, `audio-helper`, `net-helper`)
//! before launching `guesthouse-vmm` so the hypervisor can run inside strict `(deny default)`
//! Seatbelt confinement even on full online Linux desktops with shared folders and audio.

use super::dns_watch::DnsWatch;
use crate::launch::{self, Launch, ShareWay, SharedFolder};
use crate::process::{self, Pid};
use crate::vmm::native::NativeHelperSockets;
use std::fs;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub(super) const FSD_SUP_SOCK: &str = "fsd-sup.sock";
pub(super) const AUDIO_SUP_SOCK: &str = "audio-sup.sock";
pub(super) const NET_SUP_SOCK: &str = "net-sup.sock";
pub(super) const NET_CTL_SOCK: &str = crate::network::NET_CTL_SOCK;
pub(super) const USB_SUP_SOCK: &str = "usb-sup.sock";
pub(super) const MIC_SOCK: &str = "mic.sock";
pub(super) const AGENT_GUEST_SOCK: &str = launch::AGENT_GUEST_SOCKET_NAME;
pub(crate) const AGENT_V2_SOCKET_NAME: &str = "agent-v2.sock";
const DNS_WATCH_SOCK: &str = "dns-watch.sock";
const LOCAL_DNS_READY: &str = "local-dns.ready";

const FS_SUP_PID: &str = "fs-supervisor.pid";
const AUDIO_SUP_PID: &str = "audio-helper.pid";
const NET_SUP_PID: &str = "net-helper.pid";
const USB_SUP_PID: &str = "usb-helper.pid";
const AGENT_BROKER_PID: &str = "agent-broker.pid";
const LOCAL_DNS_PID: &str = "local-dns.pid";

const ALL_PID_FILES: [&str; 6] =
    [FS_SUP_PID, AUDIO_SUP_PID, NET_SUP_PID, USB_SUP_PID, AGENT_BROKER_PID, LOCAL_DNS_PID];
const ALL_SOCK_FILES: [&str; 10] = [
    FSD_SUP_SOCK,
    AUDIO_SUP_SOCK,
    NET_SUP_SOCK,
    NET_CTL_SOCK,
    USB_SUP_SOCK,
    MIC_SOCK,
    AGENT_GUEST_SOCK,
    AGENT_V2_SOCKET_NAME,
    DNS_WATCH_SOCK,
    LOCAL_DNS_READY,
];

/// Debug opt-out forcing in-process Guesthouse-Bus helpers inside `guesthouse-vmm` (`1` disables split).
const INPROCESS_HELPERS_ENV: &str = "GUESTHOUSE_VMM_INPROCESS_HELPERS";
const HELPER_READY_TIMEOUT: Duration = Duration::from_secs(3);
// vmnet can spend up to five seconds opening the bridge before the helper binds.
const BRIDGED_NET_READY_TIMEOUT: Duration = Duration::from_secs(8);
const HELPER_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const HELPER_KILL_WAIT: Duration = Duration::from_secs(1);
const VIRTIO_NET_DEFAULT_QUEUES: u16 = 1;
const VIRTIO_NET_DEFAULT_MTU: u32 = 1500;
const MISSING_HELPER_ERROR: &str = "guesthouse-bus-helper was not found beside guesthouse-vmm; refusing to run host services unsandboxed inside the VMM.";

struct HelperPlan<'a> {
    fs_share: Option<&'a SharedFolder>,
    audio_active: bool,
    net_active: bool,
    bus_net_active: bool,
}

impl<'a> HelperPlan<'a> {
    fn from_launch(launch: &'a Launch) -> Self {
        let linux = launch.kind == launch::LINUX;
        let services = launch.bus_services;
        let fs_share = if linux && launch.guesthouse_bus && services.fs {
            match &launch.shared_folder {
                Some(share @ SharedFolder { way: ShareWay::VirtioFs { .. }, .. }) => Some(share),
                _ => None,
            }
        } else {
            None
        };
        let net_active = matches!(
            launch.network.mode,
            crate::network::NetworkMode::Nat | crate::network::NetworkMode::Bridged
        );
        let bus_net_active =
            launch.guesthouse_bus && services.net && launch.network.mode == crate::network::NetworkMode::Nat;
        let audio_active = launch.guesthouse_bus && services.audio && launch.sound;
        Self { fs_share, audio_active, net_active, bus_net_active }
    }

    fn needs_any(&self) -> bool {
        self.fs_share.is_some() || self.audio_active || self.net_active
    }
}

fn inprocess_helpers_enabled(signed: bool) -> bool {
    !signed
        && crate::environment::development(INPROCESS_HELPERS_ENV)
            .and_then(|v| v.into_string().ok())
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
}

fn resolve_helper_bin(vmm_bin: &Path, launch: &Launch, signed: bool) -> Result<Option<PathBuf>, String> {
    let plan = HelperPlan::from_launch(launch);
    if !plan.needs_any() {
        return Ok(None);
    }
    if inprocess_helpers_enabled(signed) {
        return Ok(None);
    }
    crate::tools::find_bus_helper(Some(vmm_bin), signed)
        .map(Some)
        .ok_or_else(|| MISSING_HELPER_ERROR.to_owned())
}

fn optional_usb_helper_bin(vmm_bin: &Path, signed: bool) -> Option<PathBuf> {
    if inprocess_helpers_enabled(signed) {
        return None;
    }
    crate::tools::find_bus_helper(Some(vmm_bin), signed)
}

/// Validates before launching auxiliary processes that `guesthouse-bus-helper` is available
/// whenever NAT networking, Guesthouse-Audio, or VirtIO-FS requires an out-of-process helper.
pub(super) fn preflight(vmm_bin: &Path, launch: &Launch, signed: bool) -> Result<(), String> {
    resolve_helper_bin(vmm_bin, launch, signed).map(|_| ())
}

struct ManagedHelper {
    name: &'static str,
    child: Child,
    sockets: Vec<PathBuf>,
    pid_file: PathBuf,
}

/// The `guesthouse-bus-helper` processes recorded in `run_dir`.
pub(super) fn named(run_dir: &Path) -> Vec<Pid> {
    ALL_PID_FILES.iter().filter_map(|name| process::read_file(&run_dir.join(name))).collect()
}

/// Terminates any surviving `guesthouse-bus-helper` processes recorded in `run_dir`
/// (escalating to PID-verified `SIGKILL` after timeout) and removes their PID and
/// socket files. Safe to call when no helpers are left.
pub(super) fn stop_leftovers(run_dir: &Path) {
    stop_leftovers_with_timeout(run_dir, HELPER_STOP_TIMEOUT);
}

fn stop_leftovers_with_timeout(run_dir: &Path, timeout: Duration) {
    let mut left = named(run_dir);
    left.retain(process::terminate);
    // Each removes its socket as it goes: not the one of a start that follows at once.
    let deadline = Instant::now() + timeout;
    while left.iter().any(process::is_running) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
    let mut killed = Vec::new();
    for pid in &left {
        if process::is_running(pid) {
            eprintln!("guesthouse-agent: leftover helper pid {} ignored SIGTERM, sending SIGKILL", pid.pid);
            // SAFETY: `kill` has no memory effects; `is_running` verified PID and start time just above.
            if unsafe { libc::kill(pid.pid, libc::SIGKILL) } == 0 {
                killed.push(pid.clone());
            }
        }
    }
    let kill_deadline = Instant::now() + HELPER_KILL_WAIT;
    while killed.iter().any(process::is_running) && Instant::now() < kill_deadline {
        thread::sleep(Duration::from_millis(15));
    }
    for name in ALL_PID_FILES.iter().chain(&ALL_SOCK_FILES) {
        let _ = fs::remove_file(run_dir.join(name));
    }
}

/// Owns all out-of-process `guesthouse-bus-helper` child processes for a running native VM
/// and tears them down cleanly when dropped after `guesthouse-vmm` exits.
pub(super) struct BusHelperGuard {
    children: Vec<ManagedHelper>,
    dns_watch: Option<DnsWatch>,
    fs_sock: Option<PathBuf>,
    audio_sock: Option<PathBuf>,
    net_sock: Option<PathBuf>,
    usb_sock: Option<PathBuf>,
    local_dns: Option<crate::local_dns::LocalDnsRegistration>,
}

impl BusHelperGuard {
    pub(super) fn empty() -> Self {
        Self {
            children: Vec::new(),
            dns_watch: None,
            fs_sock: None,
            audio_sock: None,
            net_sock: None,
            usb_sock: None,
            local_dns: None,
        }
    }

    /// Registers `<machine>.gh.local` for the exact lifetime of the VMM via an out-of-process
    /// `guesthouse-bus-helper dns-register` process (started before the VMM so startup readiness
    /// polling is never delayed, handing off to `vmm_pid_file` when a short-lived CLI exits).
    /// Falls back to an in-process registration only when `guesthouse-bus-helper` is unavailable
    /// or does not support `dns-register`.
    pub(super) fn register_local_dns(
        &mut self,
        vmm_bin: &Path,
        run_dir: &Path,
        machine_name_or_id: &str,
        vmm_pid_file: &Path,
        signed: bool,
    ) {
        let hostname = crate::local_dns::machine_hostname(machine_name_or_id);
        if let Some(helper_bin) = crate::tools::find_bus_helper(Some(vmm_bin), signed) {
            let ready = run_dir.join(LOCAL_DNS_READY);
            let pid_file = run_dir.join(LOCAL_DNS_PID);
            let args = vec![
                "dns-register".to_owned(),
                "--name".to_owned(),
                hostname.clone(),
                "--vmm-pid-file".to_owned(),
                vmm_pid_file.display().to_string(),
                "--ready-file".to_owned(),
                ready.display().to_string(),
            ];
            if let Ok(child) =
                spawn_file_ready(&helper_bin, &args, run_dir, &ready, &pid_file, "local-dns.log")
            {
                self.children.push(ManagedHelper {
                    name: "dns-register",
                    child,
                    sockets: vec![ready],
                    pid_file,
                });
                return;
            }
        }
        match crate::local_dns::LocalDnsRegistration::register_machine(machine_name_or_id) {
            Ok(reg) => self.local_dns = Some(reg),
            Err(err) => eprintln!("guesthouse-agent: local DNS ({hostname}) unavailable: {err}"),
        }
    }

    pub(super) fn sockets(&self) -> NativeHelperSockets<'_> {
        NativeHelperSockets {
            fs: self.fs_sock.as_deref(),
            audio: self.audio_sock.as_deref(),
            net: self.net_sock.as_deref(),
            usb: self.usb_sock.as_deref(),
        }
    }

    /// Discovers `guesthouse-bus-helper` beside `vmm_bin` and starts the needed helpers
    /// (`fs-supervisor`, `audio-helper`, `net-helper`) plus optional `usb-helper` for `launch`.
    ///
    /// Fails closed whenever at least one required helper is needed (NAT/bridged networking,
    /// Guesthouse-Audio, or VirtIO-FS) and `guesthouse-bus-helper` is missing. When no required helper
    /// is needed (offline VM without VirtIO-FS or Guesthouse-Audio), still starts optional `usb-helper`
    /// if `guesthouse-bus-helper` is present, or returns an empty guard cleanly if absent or when
    /// debug-only `GUESTHOUSE_VMM_INPROCESS_HELPERS=1` opts out.
    pub(super) fn start(
        vmm_bin: &Path,
        launch: &Launch,
        run_dir: &Path,
        signed: bool,
    ) -> Result<Self, String> {
        let plan = HelperPlan::from_launch(launch);
        let required_helper_bin = resolve_helper_bin(vmm_bin, launch, signed)?;

        let mut guard = Self::empty();
        if let Some(helper_bin) = required_helper_bin.as_deref() {
            if let Some(SharedFolder {
                path,
                read_only,
                quarantine,
                way: ShareWay::VirtioFs { project_files, cache_ms, .. },
            }) = plan.fs_share
            {
                let sock = run_dir.join(FSD_SUP_SOCK);
                let mut args = vec![
                    "fs-supervisor".to_owned(),
                    "--sock".to_owned(),
                    sock.display().to_string(),
                    "--share-path".to_owned(),
                    path.display().to_string(),
                    "--tag".to_owned(),
                    launch::VIRTIOFS_TAG.to_owned(),
                    "--writable".to_owned(),
                    bool01(!*read_only),
                    "--project".to_owned(),
                    bool01(*project_files),
                    "--noflush".to_owned(),
                    "0".to_owned(),
                    "--quarantine".to_owned(),
                    bool01(*quarantine && !*read_only),
                    "--cache-ms".to_owned(),
                    cache_ms.to_string(),
                ];
                if let Some(fsd) = launch.bus_fs_bin.as_deref() {
                    args.push("--fsd-bin".to_owned());
                    args.push(fsd.display().to_string());
                }
                let pid_file = run_dir.join(FS_SUP_PID);
                let child = spawn_one(
                    helper_bin,
                    &args,
                    run_dir,
                    &sock,
                    &pid_file,
                    "fsd-sup.log",
                    HELPER_READY_TIMEOUT,
                )?;
                guard.children.push(ManagedHelper {
                    name: "fs-supervisor",
                    child,
                    sockets: vec![sock.clone()],
                    pid_file,
                });
                guard.fs_sock = Some(sock);
            }

            if plan.audio_active {
                let sock = run_dir.join(AUDIO_SUP_SOCK);
                let mic_sock = run_dir.join(MIC_SOCK);
                let args = vec![
                    "audio-helper".to_owned(),
                    "--sock".to_owned(),
                    sock.display().to_string(),
                    "--mic-sock".to_owned(),
                    mic_sock.display().to_string(),
                    "--rate".to_owned(),
                    launch::BUS_DEFAULT_AUDIO_RATE.to_string(),
                    "--channels".to_owned(),
                    launch::BUS_DEFAULT_AUDIO_CHANNELS.to_string(),
                    "--volume".to_owned(),
                    launch::BUS_DEFAULT_AUDIO_VOLUME.to_string(),
                    "--muted".to_owned(),
                    "0".to_owned(),
                    "--capture".to_owned(),
                    "1".to_owned(),
                ];
                let pid_file = run_dir.join(AUDIO_SUP_PID);
                let child = spawn_one(
                    helper_bin,
                    &args,
                    run_dir,
                    &sock,
                    &pid_file,
                    "audio-helper.log",
                    HELPER_READY_TIMEOUT,
                )?;
                guard.children.push(ManagedHelper {
                    name: "audio-helper",
                    child,
                    sockets: vec![sock.clone(), mic_sock],
                    pid_file,
                });
                guard.audio_sock = Some(sock);
            }

            if plan.net_active {
                let sock = run_dir.join(NET_SUP_SOCK);
                let ctl_sock = run_dir.join(NET_CTL_SOCK);
                let mac = launch
                    .network
                    .mac
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(crate::network::DEFAULT_MAC);
                let (queues, mtu) = if plan.bus_net_active {
                    (launch::BUS_DEFAULT_NET_QUEUES, launch::BUS_DEFAULT_NET_MTU)
                } else {
                    (VIRTIO_NET_DEFAULT_QUEUES, VIRTIO_NET_DEFAULT_MTU)
                };
                let mut args = vec![
                    "net-helper".to_owned(),
                    "--sock".to_owned(),
                    sock.display().to_string(),
                    "--mac".to_owned(),
                    mac.to_owned(),
                    "--queues".to_owned(),
                    queues.to_string(),
                    "--mtu".to_owned(),
                    mtu.to_string(),
                    "--host-loopback".to_owned(),
                    "0".to_owned(),
                ];
                let mut helper_sockets = vec![sock.clone()];
                let ready_timeout = if launch.network.mode == crate::network::NetworkMode::Bridged {
                    let iface = launch
                        .network
                        .bridge_interface
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "Bridged networking needs a host interface.".to_owned())?;
                    args.push("--bridge-interface".to_owned());
                    args.push(iface.to_owned());
                    BRIDGED_NET_READY_TIMEOUT
                } else {
                    if let Some(iface) =
                        launch.network.only_through.as_deref().map(str::trim).filter(|s| !s.is_empty())
                    {
                        let dns = launch
                            .network
                            .only_through_dns
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| format!("VPN pinning through {iface} needs a DNS server IP."))?;
                        args.push("--only-through".to_owned());
                        args.push(iface.to_owned());
                        args.push("--dns".to_owned());
                        args.push(dns.to_owned());
                        args.push("--ipv6".to_owned());
                        args.push(bool01(launch.network.only_through_ipv6));
                    } else {
                        match DnsWatch::bind(run_dir.join(DNS_WATCH_SOCK)) {
                            Ok(watch) => {
                                args.push("--dns-watch-sock".to_owned());
                                args.push(watch.socket_path().display().to_string());
                                guard.dns_watch = Some(watch);
                            }
                            Err(err) => {
                                eprintln!("guesthouse-agent: live DNS watcher unavailable: {err}");
                            }
                        }
                    }
                    args.push("--ctl-sock".to_owned());
                    args.push(ctl_sock.display().to_string());
                    helper_sockets.push(ctl_sock);
                    for fwd in &launch.network.forwards {
                        args.push("--hostfwd".to_owned());
                        args.push(format!("{}:{}:{}", fwd.protocol.name(), fwd.host, fwd.guest));
                    }
                    if matches!(
                        &launch.shared_folder,
                        Some(SharedFolder { way: ShareWay::WebDav { socket: true, .. }, .. })
                    ) {
                        let webdav_sock = run_dir.join(launch::WEBDAV_SOCKET);
                        args.push("--guestfwd".to_owned());
                        args.push(format!(
                            "{}:80:{}",
                            guesthouse_share_core::SHARE_ADDRESS,
                            webdav_sock.display()
                        ));
                    }
                    HELPER_READY_TIMEOUT
                };
                let pid_file = run_dir.join(NET_SUP_PID);
                let child =
                    spawn_one(helper_bin, &args, run_dir, &sock, &pid_file, "net-helper.log", ready_timeout)?;
                guard.children.push(ManagedHelper {
                    name: "net-helper",
                    child,
                    sockets: helper_sockets,
                    pid_file,
                });
                guard.net_sock = Some(sock);
            }
        }

        if let Some(helper_bin) = required_helper_bin.or_else(|| optional_usb_helper_bin(vmm_bin, signed)) {
            let sock = run_dir.join(USB_SUP_SOCK);
            let pid_file = run_dir.join(USB_SUP_PID);
            let vmm_pid_file = run_dir.join(crate::vmm::NATIVE_PID_FILE);
            let args = vec![
                "usb-helper".to_owned(),
                "--sock".to_owned(),
                sock.display().to_string(),
                "--vmm-pid-file".to_owned(),
                vmm_pid_file.display().to_string(),
            ];
            match spawn_one(
                &helper_bin,
                &args,
                run_dir,
                &sock,
                &pid_file,
                "usb-helper.log",
                HELPER_READY_TIMEOUT,
            ) {
                Ok(child) => {
                    guard.children.push(ManagedHelper {
                        name: "usb-helper",
                        child,
                        sockets: vec![sock.clone()],
                        pid_file,
                    });
                    guard.usb_sock = Some(sock);
                }
                Err(err) => {
                    eprintln!("guesthouse-agent: optional usb-helper did not start: {err}");
                }
            }
        }

        if (launch.kind == launch::LINUX || launch.kind == launch::WINDOWS)
            && let Some(helper_bin) = crate::tools::find_bus_helper(Some(vmm_bin), signed)
        {
            let guest_sock = run_dir.join(AGENT_GUEST_SOCK);
            let client_sock = run_dir.join(AGENT_V2_SOCKET_NAME);
            let pid_file = run_dir.join(AGENT_BROKER_PID);
            let vmm_pid_file = run_dir.join(crate::vmm::NATIVE_PID_FILE);
            let args = vec![
                "agent-broker".to_owned(),
                "--guest-socket".to_owned(),
                guest_sock.display().to_string(),
                "--client-socket".to_owned(),
                client_sock.display().to_string(),
                "--vmm-pid-file".to_owned(),
                vmm_pid_file.display().to_string(),
            ];
            match spawn_background(&helper_bin, &args, run_dir, &client_sock, &pid_file, "agent-broker.log") {
                Ok(child) => guard.children.push(ManagedHelper {
                    name: "agent-broker",
                    child,
                    sockets: vec![client_sock],
                    pid_file,
                }),
                Err(err) => eprintln!("guesthouse-agent: optional agent-broker did not start: {err}"),
            }
        }

        Ok(guard)
    }
}

impl Drop for BusHelperGuard {
    fn drop(&mut self) {
        self.dns_watch.take();
        for helper in &self.children {
            // SAFETY: positive child PID owned by this process; sending SIGTERM triggers clean exit.
            unsafe {
                libc::kill(helper.child.id() as libc::pid_t, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + HELPER_STOP_TIMEOUT;
        for helper in &mut self.children {
            loop {
                match helper.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
                    Ok(None) => {
                        let _ = helper.child.kill();
                        let _ = helper.child.wait();
                        break;
                    }
                    Err(_) => break,
                }
            }
            // The next run may have a helper of its own under these names by now.
            let id = helper.child.id() as i32;
            if process::read_file(&helper.pid_file).is_some_and(|named| named.pid == id) {
                for file in helper.sockets.iter().chain([&helper.pid_file]) {
                    let _ = fs::remove_file(file);
                }
            }
            let _ = helper.name;
        }
    }
}

fn bool01(v: bool) -> String {
    if v { "1".to_owned() } else { "0".to_owned() }
}

fn socket_ready(socket: &Path) -> bool {
    // Connecting verifies `listen()` has completed (avoiding the bind->listen ECONNREFUSED window).
    // All four macOS helpers treat an immediate unauthenticated EOF before HELLO as a no-op probe
    // without exiting single-session mode or rejecting the subsequent VMM session.
    socket.exists() && UnixStream::connect(socket).is_ok()
}

fn spawn_background(
    helper_bin: &Path,
    args: &[String],
    run_dir: &Path,
    socket: &Path,
    pid_file: &Path,
    log_name: &str,
) -> Result<Child, String> {
    let name = args.first().expect("helper arguments start with the subcommand");
    let _ = fs::remove_file(socket);
    let _ = fs::remove_file(pid_file);
    let log = crate::agent_log::output(&run_dir.join(log_name), false)
        .map_err(|e| format!("cannot write {log_name}: {e}"))?;
    let mut cmd = crate::environment::Child::Tool.command(helper_bin);
    cmd.args(args)
        .current_dir(run_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0);
    let child = cmd.spawn().map_err(|e| format!("cannot start guesthouse-bus-helper {name}: {e}"))?;
    let pid = crate::process::identify(child.id() as i32)
        .unwrap_or(crate::process::Pid { pid: child.id() as i32, started: "0.000000".into() });
    let _ = crate::process::write_file(pid_file, &pid);
    Ok(child)
}

fn spawn_file_ready(
    helper_bin: &Path,
    args: &[String],
    run_dir: &Path,
    ready_file: &Path,
    pid_file: &Path,
    log_name: &str,
) -> Result<Child, String> {
    let name = args.first().expect("helper arguments start with the subcommand");
    let _ = fs::remove_file(ready_file);
    let _ = fs::remove_file(pid_file);
    let log = crate::agent_log::output(&run_dir.join(log_name), false)
        .map_err(|e| format!("cannot write {log_name}: {e}"))?;
    let mut cmd = crate::environment::Child::Tool.command(helper_bin);
    cmd.args(args)
        .current_dir(run_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start guesthouse-bus-helper {name}: {e}"))?;
    let pid = crate::process::identify(child.id() as i32)
        .unwrap_or(crate::process::Pid { pid: child.id() as i32, started: "0.000000".into() });
    let _ = crate::process::write_file(pid_file, &pid);
    let deadline = Instant::now() + HELPER_READY_TIMEOUT;
    while Instant::now() < deadline {
        if ready_file.is_file() {
            return Ok(child);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = fs::remove_file(pid_file);
                return Err(format!("guesthouse-bus-helper {name} exited early ({status})"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(15)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(pid_file);
                return Err(format!("wait guesthouse-bus-helper {name}: {e}"));
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(pid_file);
    Err(format!("guesthouse-bus-helper {name} did not signal {}", ready_file.display()))
}

fn spawn_one(
    helper_bin: &Path,
    args: &[String],
    run_dir: &Path,
    socket: &Path,
    pid_file: &Path,
    log_name: &str,
    ready_timeout: Duration,
) -> Result<Child, String> {
    let name = args.first().expect("helper arguments start with the subcommand");
    let _ = fs::remove_file(socket);
    let _ = fs::remove_file(pid_file);
    let log = crate::agent_log::output(&run_dir.join(log_name), false)
        .map_err(|e| format!("cannot write {log_name}: {e}"))?;
    let mut cmd = crate::environment::Child::Tool.command(helper_bin);
    cmd.args(args)
        .current_dir(run_dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start guesthouse-bus-helper {name}: {e}"))?;
    let pid = crate::process::identify(child.id() as i32)
        .unwrap_or(crate::process::Pid { pid: child.id() as i32, started: "0.000000".into() });
    let _ = crate::process::write_file(pid_file, &pid);
    let deadline = Instant::now() + ready_timeout;
    while Instant::now() < deadline {
        if socket_ready(socket) {
            return Ok(child);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = fs::remove_file(pid_file);
                return Err(format!("guesthouse-bus-helper {name} exited early ({status})"));
            }
            Ok(None) => thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(pid_file);
                return Err(format!("wait guesthouse-bus-helper {name}: {e}"));
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_file(pid_file);
    Err(format!("guesthouse-bus-helper {name} did not create {}", socket.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::{BusServices, DiskFlush};
    use crate::network::{NetworkMode, NetworkSettings};
    use crate::vmm::{VmmPreference, native::command_args_with_helpers};
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;

    fn write_executable_script(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn offline_linux_launch(run_dir: &Path) -> Launch {
        Launch {
            kind: launch::LINUX.to_owned(),
            scale: launch::DEFAULT_SCALE,
            keyboard: None,
            sound: false,
            sound_on: false,
            tso: false,
            nested: false,
            large_mtu: false,
            memory_give_back: false,
            host_swap_mb: 0,
            guesthouse_bus: true,
            bus_services: BusServices::default(),
            bus_fs_bin: None,
            kosm_rom: None,
            hostmem_mb: 0,
            cores: 2,
            memory_mb: 2048,
            disk: run_dir.join("disk.raw"),
            disk_flush: DiskFlush::Fsync,
            system_disk_virtio: true,
            firmware_code: run_dir.join("code.fd"),
            firmware_vars: run_dir.join("vars.fd"),
            stick: None,
            manual_linux: false,
            installer: None,
            disk_first: true,
            disc: None,
            answer_disc: None,
            installer_boot: None,
            modes: vec!["1280x800@60".to_owned()],
            frame_name: "test.frame".to_owned(),
            run_dir: run_dir.to_path_buf(),
            control_socket: run_dir.join(crate::vmm::NATIVE_CONTROL_SOCKET),
            clipboard_socket: run_dir.join("clip.sock"),
            guest_agent_socket: run_dir.join("agent.sock"),
            app_windows_socket: None,
            host_socket: run_dir.join("host.sock"),
            host_control: run_dir.join("host-control.sock"),
            shared_folder: None,
            extra_disks: Vec::new(),
            network: NetworkSettings { mode: NetworkMode::None, ..Default::default() },
            tpm_state: None,
            tpm_socket: None,
            secure_boot: false,
            vmm: VmmPreference::Auto,
            hdr: None,
        }
    }

    #[test]
    fn offline_linux_vm_skips_required_helpers_but_runs_optional_usb_helper() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let bin_dir = dir.path().join("bin");
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&run_dir).unwrap();
        let vmm_bin = bin_dir.join("guesthouse-vmm");
        write_executable_script(&vmm_bin, "#!/bin/sh\nexit 0\n");

        let launch = offline_linux_launch(&run_dir);
        assert!(!HelperPlan::from_launch(&launch).needs_any());

        // Missing helper binary must not fail closed for an offline/silent/no-share VM.
        preflight(&vmm_bin, &launch, true).unwrap();
        assert_eq!(optional_usb_helper_bin(&vmm_bin, true), None);
        let guard = BusHelperGuard::start(&vmm_bin, &launch, &run_dir, true).unwrap();
        assert_eq!(guard.sockets().fs, None);
        assert_eq!(guard.sockets().audio, None);
        assert_eq!(guard.sockets().net, None);
        assert_eq!(guard.sockets().usb, None);
        drop(guard);

        // When guesthouse-bus-helper is present beside guesthouse-vmm, usb-helper still starts.
        let helper_bin = bin_dir.join(crate::tools::BUS_HELPER_BINARY);
        let helper_script = concat!(
            "#!/usr/bin/python3\n",
            "import os, signal, socket, sys\n",
            "args = sys.argv[1:]\n",
            "sock_path = args[args.index('--sock') + 1]\n",
            "with open(os.path.join(os.path.dirname(sock_path), 'usb-helper.args'), 'w') as f:\n",
            "    f.write('\\n'.join(args) + '\\n')\n",
            "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
            "s.bind(sock_path)\n",
            "s.listen(8)\n",
            "def stop(*_):\n",
            "    s.close()\n",
            "    sys.exit(0)\n",
            "signal.signal(signal.SIGTERM, stop)\n",
            "while True:\n",
            "    conn, _ = s.accept()\n",
            "    conn.close()\n",
        );
        write_executable_script(&helper_bin, helper_script);

        assert_eq!(optional_usb_helper_bin(&vmm_bin, true), Some(helper_bin));
        let guard = BusHelperGuard::start(&vmm_bin, &launch, &run_dir, true)
            .expect("offline muted VM must start usb-helper when helper binary exists");
        let sockets = guard.sockets();
        assert_eq!(sockets.fs, None);
        assert_eq!(sockets.audio, None);
        assert_eq!(sockets.net, None);
        let usb_sock = run_dir.join(USB_SUP_SOCK);
        assert_eq!(sockets.usb, Some(usb_sock.as_path()));

        let vmm_args = command_args_with_helpers(&launch, &run_dir, None, launch.bus_services, sockets);
        assert!(
            vmm_args.windows(2).any(|w| w == ["--usb-helper-sock", usb_sock.to_str().unwrap()]),
            "{vmm_args:?}"
        );
        assert!(vmm_args.windows(2).any(|w| w == ["--xhci", "1"]), "{vmm_args:?}");
        assert!(
            vmm_args
                .windows(2)
                .any(|w| w == ["--camera-sock", run_dir.join("camera.sock").to_str().unwrap()]),
            "{vmm_args:?}"
        );

        let recorded = fs::read_to_string(run_dir.join("usb-helper.args")).unwrap();
        assert!(recorded.starts_with("usb-helper\n"), "{recorded}");

        drop(guard);
        assert!(!usb_sock.exists(), "usb-sup.sock should be cleaned up on drop");
        assert!(!run_dir.join(USB_SUP_PID).exists(), "usb-helper.pid should be cleaned up on drop");
    }

    #[test]
    fn spawn_one_waits_for_listen_and_keeps_single_session_helper_alive() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let run_dir = dir.path().join("run");
        fs::create_dir_all(&run_dir).unwrap();

        let helper_bin = dir.path().join("single-session-helper");
        // Reproduces the bind()->listen() window (150 ms delay) AND single-session helper
        // semantics: an unauthenticated EOF probe must NOT terminate the helper, while a
        // real session sending HELLO completes and exits cleanly.
        let script = concat!(
            "#!/usr/bin/python3\n",
            "import socket, sys, time\n",
            "sock_path = sys.argv[2]\n",
            "s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)\n",
            "s.bind(sock_path)\n",
            "time.sleep(0.15)\n",
            "s.listen(8)\n",
            "while True:\n",
            "    conn, _ = s.accept()\n",
            "    data = conn.recv(64)\n",
            "    if not data:\n",
            "        conn.close()\n",
            "        continue\n",
            "    if data == b'HELLO':\n",
            "        conn.sendall(b'OK')\n",
            "        conn.close()\n",
            "        s.close()\n",
            "        sys.exit(0)\n",
            "    conn.close()\n",
        );
        write_executable_script(&helper_bin, script);

        let sock = run_dir.join("single.sock");
        let pid_file = run_dir.join("single.pid");
        let args = vec!["single-session".to_owned(), sock.display().to_string()];

        let started = Instant::now();
        let mut child =
            spawn_one(&helper_bin, &args, &run_dir, &sock, &pid_file, "single.log", HELPER_READY_TIMEOUT)
                .expect("spawn_one should wait until listen()");
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "spawn_one returned before helper finished bind->listen delay ({:?})",
            started.elapsed()
        );

        // Helper must still be alive after the readiness probe and accept the real session immediately.
        assert!(child.try_wait().unwrap().is_none(), "readiness probe killed single-session helper");
        let mut client = UnixStream::connect(&sock).expect("immediate VMM connect must not hit ECONNREFUSED");
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client.write_all(b"HELLO").unwrap();
        let mut reply = [0u8; 2];
        client.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"OK");

        let status = child.wait().unwrap();
        assert!(status.success(), "single-session helper did not exit cleanly after real session: {status}");
    }

    #[test]
    fn stop_leftovers_terminates_recorded_helper_and_cleans_pid_and_socket_files() {
        let dir = std::env::temp_dir().join(format!("gh-bus-leftover-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let mut sleeper = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let pid = crate::process::identify(sleeper.id() as i32).unwrap();
        crate::process::write_file(&dir.join(AUDIO_SUP_PID), &pid).unwrap();
        fs::write(dir.join(AUDIO_SUP_SOCK), b"").unwrap();
        fs::write(dir.join(MIC_SOCK), b"").unwrap();
        fs::write(dir.join(NET_SUP_PID), b"999999 0.0\n").unwrap();

        stop_leftovers(&dir);

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut exited = false;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = sleeper.try_wait() {
                exited = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        if !exited {
            let _ = sleeper.kill();
        }
        let _ = sleeper.wait();
        assert!(exited, "stop_leftovers must terminate recorded helper");
        for name in ALL_PID_FILES {
            assert!(!dir.join(name).exists(), "{name} should be removed");
        }
        for name in ALL_SOCK_FILES {
            assert!(!dir.join(name).exists(), "{name} should be removed");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stop_leftovers_escalates_to_sigkill_when_helper_ignores_sigterm() {
        use std::os::unix::process::ExitStatusExt;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let ready = dir.path().join("trapped");
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("trap '' TERM; : > '{}'; exec sleep 30", ready.display())])
            .spawn()
            .unwrap();
        let ready_deadline = Instant::now() + Duration::from_secs(3);
        while !ready.exists() {
            assert!(Instant::now() < ready_deadline, "helper never installed SIGTERM trap");
            thread::sleep(Duration::from_millis(10));
        }

        let pid = crate::process::identify(child.id() as i32).unwrap();
        crate::process::write_file(&dir.path().join(NET_SUP_PID), &pid).unwrap();
        fs::write(dir.path().join(NET_SUP_SOCK), b"").unwrap();

        stop_leftovers_with_timeout(dir.path(), Duration::from_millis(200));

        let status = child.wait().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));
        assert!(!dir.path().join(NET_SUP_PID).exists());
        assert!(!dir.path().join(NET_SUP_SOCK).exists());
    }
}

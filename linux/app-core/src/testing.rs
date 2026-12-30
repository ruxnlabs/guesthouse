//! What the tests share: scratch folders, and contexts that can't reach the real PC.

use crate::context::Context;
use crate::firmware::Firmware;
use crate::guest_end::GuestEnd;
use crate::machine::Machine;
use crate::monitor::MAIN_SOCKET;
use crate::paths::{Paths, Variables};
use guesthouse_basics::capped_line::read_capped_line;
use guesthouse_daemon::slot::Slot;
use std::fs;
use std::io::BufReader;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

/// So that no test depends on how much this PC has free. One about the limit sets its own.
const PLENTY_OF_GIB: u64 = 64;

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A folder that goes when the test ends.
pub struct Scratch(PathBuf);

impl Scratch {
    pub fn new() -> Self {
        Self::in_folder(&std::env::temp_dir())
    }

    /// One on the drive this folder is on.
    pub fn in_folder(place: &Path) -> Self {
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = place.join(format!("guesthouse-test-{}-{number}", std::process::id()));
        fs::create_dir_all(&folder).unwrap();
        Self(folder)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn root(&self) -> &Path {
        &self.0
    }

    /// Writes a program that can be run. A child writes it and not this process: a file this process
    /// has open for writing can be held open for a moment by a fork in another test, and then a run of
    /// it fails.
    pub fn program(&self, name: &str, text: &str) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut writer = Command::new("sh")
            .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        writer.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        assert!(writer.wait().unwrap().success());
        path
    }

    /// Writes a file, making its folder.
    pub fn write(&self, name: &str, data: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, data).unwrap();
        path
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A socket that nobody listens on, as a program that was killed leaves it. It's shut down and not only
/// dropped: a child that another test starts has a copy until its program runs, and would listen on.
pub fn dead_socket(path: &Path) {
    let listener = UnixListener::bind(path).unwrap();
    rustix::net::shutdown(&listener, rustix::net::Shutdown::Both).unwrap();
}

/// Paths that all lie in the scratch folder, so that no test can touch a real machine, a real run
/// folder or real shared memory.
pub fn scratch_paths(scratch: &Scratch) -> Paths {
    let folder = |name: &str| scratch.path(name).to_str().unwrap().to_owned();
    let (home, shm, program) = (folder("home"), folder("shm"), folder("program"));
    // As a real program folder does, this means GPU machines are possible.
    fs::create_dir_all(scratch.path("program/guest")).unwrap();
    let runtime = folder("xdg-run");
    let mut paths = Paths::new(
        &Variables::of(&[
            ("HOME", &home),
            ("XDG_RUNTIME_DIR", &runtime),
            ("GUESTHOUSE_SHARED_MEMORY", &shm),
            ("GUESTHOUSE_PROGRAM", &program),
        ]),
        None,
    );
    paths.firmware = Firmware {
        code: scratch.path("firmware/code"),
        vars: scratch.write("firmware/vars", "blank firmware settings"),
        code_without_smm: Some(scratch.path("firmware/code-without-smm")),
        code_secure: scratch.path("firmware/code-secure.qcow2"),
        vars_secure: scratch.write("firmware/vars-secure", "firmware settings with keys"),
    };
    fs::create_dir_all(&paths.shared_memory).unwrap();
    paths
}

/// A `guesthouse-vmm` in the context's program folder and its helper, which only have to be there, and the
/// raw firmware its backend takes beside the qcow2 one.
pub fn with_native_backend(scratch: &Scratch, context: &Context) -> PathBuf {
    for code in ["code", "code-without-smm", "code-secure.fd"] {
        scratch.write(&format!("firmware/{code}"), "firmware");
    }
    let name = context.paths.binaries.join(crate::vmm_backend::NATIVE_VMM_BINARY);
    let program = scratch.program("native/guesthouse-vmm", "#!/bin/sh\nexit 1\n");
    fs::create_dir_all(&context.paths.binaries).unwrap();
    fs::rename(program, &name).unwrap();
    scratch.program(TEST_BUS_HELPER, "#!/bin/sh\nexit 1\n");
    name
}

const TEST_BUS_HELPER: &str = "program/guesthouse-bus-helper";

/// [`with_native_backend`] in a build that lacks the helper.
pub fn without_bus_helper(scratch: &Scratch) {
    fs::remove_file(scratch.path(TEST_BUS_HELPER)).unwrap();
}

/// Has the machine, which is saved with this, run a plugin with a serial port and TCP port 43241 in the guest.
pub fn with_guest_port_plugin(scratch: &Scratch, context: &Context, machine: &crate::machine::Machine) {
    const MANIFEST: &str = "api = 1\nid = \"echo\"\nname = \"Echo\"\nversion = \"1.0.0\"\nrun = \"external\"\n\
        capabilities = [\"guest-port\"]\n\
        [[guest_port]]\nname = \"control\"\nkind = \"serial\"\n\
        [[guest_port]]\nname = \"bulk\"\nkind = \"tcp\"\nguest = 43241\n";
    use guesthouse_plugins_core::{MachinePlugins, folder_sha256};

    machine.save(context).unwrap();
    scratch.write("download/plugin.toml", MANIFEST);
    let entry = crate::plugins::install(context, &scratch.path("download")).unwrap();
    let mut record = MachinePlugins::read(&machine.folder(context));
    record.agree(&entry.manifest, &folder_sha256(&entry.folder).unwrap());
    record.write(&machine.folder(context)).unwrap();
}

/// Run each choice in a process of its own so parallel tests keep their usual backend.
pub fn with_backend_overrides(check: impl FnOnce(crate::vmm_backend::VmmBackend)) {
    in_backend_environments(&["native", "qemu", "auto"], |forced| check(forced.unwrap()));
}

/// [`with_backend_overrides`], and without one as well: for what must not go by the environment.
pub fn whatever_the_backend_override(check: impl FnOnce(Option<crate::vmm_backend::VmmBackend>)) {
    in_backend_environments(&["", "native", "qemu", "auto"], check);
}

fn in_backend_environments(backends: &[&str], check: impl FnOnce(Option<crate::vmm_backend::VmmBackend>)) {
    use crate::vmm_backend::{VMM_BACKEND_ENV, VmmBackend};

    if std::env::var_os("GUESTHOUSE_TEST_BACKEND").is_some() {
        return check(VmmBackend::from_env());
    }
    for backend in backends {
        let run = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap()])
            .env("GUESTHOUSE_TEST_BACKEND", "1")
            .env(VMM_BACKEND_ENV, backend)
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success() && output.contains("1 passed"), "{backend:?}: {output}");
    }
}

/// Keep the environment of every other test unchanged, including those for the QEMU default.
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn opted_in_to_native_windows() -> bool {
    if std::env::var("GUESTHOUSE_VMM_WINDOWS_INSTALL").as_deref() == Ok("direct") {
        assert!(crate::native_limits::direct_windows_install());
        return true;
    }
    let run = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap()])
        .env("GUESTHOUSE_VMM_WINDOWS_INSTALL", "direct")
        .env_remove("GUESTHOUSE_VMM_BACKEND")
        .output()
        .unwrap();
    let output = String::from_utf8_lossy(&run.stdout);
    assert!(run.status.success() && output.contains("1 passed"), "{output}");
    false
}

/// A task program that does only `keep-log`, as a file without its size limit.
pub const PRETEND_KEEPER: &str = "#!/bin/sh\n[ \"$1\" = keep-log ] && exec cat >> \"$2\"\nexit 1\n";

pub fn scratch_context(scratch: &Scratch) -> Context {
    let mut context = Context::new(scratch_paths(scratch), crate::slots::first());
    context.processes = scratch.path("proc");
    context.kvm = scratch.write("kvm", "");
    // What keeps QEMU's output and serial port in the run folder: the task program's keep-log.
    scratch.program("program/guesthouse-task", PRETEND_KEEPER);
    context.memory_holders = context.processes.clone();
    fs::create_dir_all(&context.processes).unwrap();
    // Nor does it have drives, or use any, unless a test says so.
    context.block_devices = scratch.path("block");
    context.drive_ids = scratch.path("drive-ids");
    context.partition_ids = scratch.path("partition-ids");
    context.mount_table = scratch.path("mountinfo");
    context.swaps = scratch.path("swaps");
    context.udev_data = scratch.path("udev");
    // A test's PC has no card unless it makes one, whatever cards this PC has.
    context.drm_class = scratch.path("drm");
    context.pci_devices = scratch.path("pci");
    context.pci_names = scratch.path("pci.ids");
    context.iommu_dev = scratch.path("dev/iommu");
    context.vfio_devices = scratch.path("dev/vfio/devices");
    context.reserve_memory = crate::guest_memory::GuestMemory::sized;
    // A test's pretend programs are shell scripts, which no jail would let run as they do.
    context.jail_offer = |_| crate::jailing::Offer::nothing();
    context.ram_limit = Some(PLENTY_OF_GIB);
    // Nor is it short of RAM, however little this PC has free.
    let plenty_kib = PLENTY_OF_GIB << 20;
    context.meminfo =
        scratch.write("meminfo", format!("MemTotal: {plenty_kib} kB\nMemAvailable: {plenty_kib} kB\n"));
    // Nor does it lack the jail, its cards' devices or udmabuf's room, whatever this PC has.
    context.jail_support = || guesthouse_jail::Support { landlock_abi: 10, seccomp: true };
    context.may_open = |_| true;
    context.card_memories = String::new;
    context.security_modules = scratch.write("lsm", "capability,landlock");
    context.apparmor = scratch.path("apparmor.d");
    context.udmabuf_limit = scratch.path("udmabuf-limit");
    context.scope = Arc::new(crate::scope::NoScope);
    context
}

/// This test process as the slot's QEMU of `machine`, while this is kept: it answers on the slot's
/// monitor, where it says it forwards each guest port of `forwards` from the loopback port beside it,
/// its words open the machine's disk, and the context's `/proc` shows its open files and this PC's
/// sockets as they are.
pub struct ActingQemu {
    monitor: PathBuf,
    stop: Arc<AtomicBool>,
    chardevs: Arc<Mutex<Vec<String>>>,
}

impl ActingQemu {
    /// From now on its monitor's list of character devices has this one too.
    pub fn add_chardev(&self, label: &str) {
        self.chardevs.lock().unwrap().push(label.to_owned());
    }
}

impl Drop for ActingQemu {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the monitor's thread, which then lets go of the socket.
        let _ = UnixStream::connect(&self.monitor);
    }
}

/// QEMU's table of its user network's connections, with a line for each forward. QEMU lines its
/// columns up with more spaces than one.
fn usernet_table(tcp: &[(u16, u16)], udp: &[(u16, u16)]) -> String {
    let mut table = "Protocol[State] FD Source-Address Port Dest.-Address Port RecvQ SendQ\n".to_owned();
    for (kind, forwards) in [("TCP", tcp), ("UDP", udp)] {
        for (guest, host) in forwards {
            table += &format!("{kind}[HOST_FORWARD] 13 127.0.0.1 {host} 10.0.2.15 {guest} 0 0\n");
        }
    }
    table
}

/// The longest line the stand-in monitor reads.
const MOST_MONITOR_LINE: usize = 1 << 16;

fn serve_monitor(stream: UnixStream, table: &str, chardevs: &Mutex<Vec<String>>) {
    let Ok(mut writer) = stream.try_clone() else { return };
    let _ = writer.write_all(b"{\"QMP\": {\"version\": {}, \"capabilities\": []}}\n");
    let mut reader = BufReader::new(stream);
    while let Ok(Some(line)) = read_capped_line(&mut reader, MOST_MONITOR_LINE) {
        let request: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
        let device = |label: &str, open: bool| serde_json::json!({"label": label, "filename": "unix:", "frontend-open": open});
        let words = request["arguments"]["command-line"].as_str();
        let answer = if (request["execute"].as_str(), words)
            == (Some("human-monitor-command"), Some("info usernet"))
        {
            serde_json::json!({"return": table})
        } else if request["execute"].as_str() == Some("query-chardev") {
            // Its own monitor, which this very question holds open, and what the test plugged in.
            let plugged = chardevs.lock().unwrap();
            let devices: Vec<_> = std::iter::once(device("monitor0", true))
                .chain(plugged.iter().map(|label| device(label, false)))
                .collect();
            serde_json::json!({"return": devices})
        } else {
            serde_json::json!({"return": {}})
        };
        let _ = writeln!(writer, "{}", guesthouse_basics::json_text::compact(&answer));
    }
}

#[must_use]
pub fn act_as_qemu(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    forwards: &[(u16, u16)],
) -> ActingQemu {
    act_as_qemu_with_udp(context, machine, slot, forwards, &[])
}

/// The same, with UDP forwards too, each a guest port and the loopback port beside it.
#[must_use]
pub fn act_as_qemu_with_udp(
    context: &Context,
    machine: &Machine,
    slot: Option<Slot>,
    forwards: &[(u16, u16)],
    udp: &[(u16, u16)],
) -> ActingQemu {
    context.make_run_folder(slot).unwrap();
    let pid = std::process::id();
    let folder = context.processes.join(pid.to_string());
    fs::create_dir_all(&folder).unwrap();
    let words = format!("qemu\0-drive\0file={},format=qcow2\0", crate::text::qemu_value(&machine.disk));
    fs::write(folder.join("cmdline"), words).unwrap();
    let _ = symlink(format!("/proc/{pid}/fd"), folder.join("fd"));
    let _ = symlink("/proc/net", context.processes.join("net"));
    let monitor = context.run_folder(slot).join(MAIN_SOCKET);
    let _ = fs::remove_file(&monitor);
    let listener = UnixListener::bind(&monitor).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let table = usernet_table(forwards, udp);
    let chardevs = Arc::new(Mutex::new(Vec::new()));
    let devices = chardevs.clone();
    thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            if stopping.load(Ordering::SeqCst) {
                return;
            }
            let (table, devices) = (table.clone(), devices.clone());
            thread::spawn(move || serve_monitor(stream, &table, &devices));
        }
    });
    ActingQemu { monitor, stop, chardevs }
}

/// A machine of its own with this test process as its QEMU, which forwards one port of the guest from
/// a loopback port, while it is kept: for a test that only needs a way to a port of a guest.
pub struct QemuStandIn {
    context: Context,
    machine: Machine,
    guest_port: u16,
    _qemu: ActingQemu,
    _scratch: Scratch,
}

impl QemuStandIn {
    pub fn forwarding(guest_port: u16, host_port: u16) -> Self {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = Machine::new("vm", "vm", &scratch.path("vm.qcow2").display().to_string(), "/v");
        let qemu = act_as_qemu(&context, &machine, None, &[(guest_port, host_port)]);
        Self { context, machine, guest_port, _qemu: qemu, _scratch: scratch }
    }

    /// The guest's port, as the app reaches it.
    pub fn end(&self) -> GuestEnd {
        GuestEnd::new(&self.context, &self.machine, None, self.guest_port)
    }
}

/// A loopback port that nothing listens on, held for as long as this is kept: a connection to it is
/// refused, and no listener made meanwhile, by this test or one beside it, is given the port. A port
/// found by opening a listener and closing it is free again at once, and the next listener may get it.
pub struct UnheardPort {
    pub port: u16,
    _socket: std::os::fd::OwnedFd,
}

impl UnheardPort {
    pub fn take() -> Self {
        use rustix::net::{AddressFamily, SocketType, bind, getsockname, socket};
        use std::net::{Ipv4Addr, SocketAddrV4};
        // Bound and never listening, and without SO_REUSEADDR, so that no other socket may share it.
        let socket = socket(AddressFamily::INET, SocketType::STREAM, None).unwrap();
        bind(&socket, &SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = SocketAddrV4::try_from(getsockname(&socket).unwrap()).unwrap().port();
        Self { port, _socket: socket }
    }
}

#[cfg(test)]
mod tests {
    use super::UnheardPort;
    use std::io::ErrorKind;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    #[test]
    fn an_unheard_port_refuses_a_connection_and_is_given_to_no_listener() {
        let unheard = UnheardPort::take();
        let address = (Ipv4Addr::LOCALHOST, unheard.port);
        assert_eq!(TcpStream::connect(address).unwrap_err().kind(), ErrorKind::ConnectionRefused);
        assert_eq!(TcpListener::bind(address).unwrap_err().kind(), ErrorKind::AddrInUse);
    }
}

// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Many machines side by side, all copies of one: that nothing of theirs collides, that none is one too many,
//! that their disks share the blocks they have in common, and that one without a network still has its agent.
//! `fake_vmm` stands in for `guesthouse-vmm`, so no guest runs here.
#![cfg(target_os = "macos")]

mod support;

use guesthouse_core::agent::{Agent, Config, PID_FILE};
use guesthouse_core::duplicate::{duplicate, duplicate_with_options};
use guesthouse_core::guest_exec::{
    AGENT_V2_SOCKET_NAME, AgentSockConnector, ExecOptions, GuestConnector, GuestPathStyle, Output, run_exec,
};
use guesthouse_core::launch::{Launch, MAX_SOCKET_PATH};
use guesthouse_core::network::NetworkMode;
use guesthouse_core::protocol::Response;
use guesthouse_core::start_checks::{Check, Running, TIGHT_LEFTOVER_MB, judge};
use guesthouse_core::store::{self, Machine};
use guesthouse_core::{cli, process, remote, throwaway, vmm};
use guesthouse_guest_exec::v2::{V2FrameDecoder, decode_open_v2, encode_exec_result_v2};
use guesthouse_guest_exec::{ExecOpen, ExecResultPayload, FrameType, OpenKind, encode_frame};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::hash::Hash;
use std::io::{Read, Write};
use std::mem;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(30);
/// The socket that the VMM has the guest's end of the agent's port on.
const GUEST_SOCKET: &str = "agent-v2g.sock";
const COPIES: usize = 5;

/// A support folder, removed afterwards.
struct Support(PathBuf);

impl Drop for Support {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Support {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ghp-{}-{number}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("Machines")).unwrap();
        Self(path)
    }

    fn machines(&self) -> PathBuf {
        self.0.join("Machines")
    }

    fn make(&self, id: &str, kind: &str, network: Value, disk: &[u8]) {
        let folder = self.machines().join(id);
        fs::create_dir_all(&folder).unwrap();
        for (file, bytes) in [("disk.img", disk), ("code.fd", b"code"), ("vars.fd", b"vars")] {
            let mut file = fs::File::create(folder.join(file)).unwrap();
            file.write_all(bytes).unwrap();
            file.sync_all().unwrap();
        }
        let settings = json!({
            "name": id, "kind": kind, "cores": 2, "memory_mb": 512, "disk": "disk.img",
            "firmware_code": "code.fd", "firmware_vars": "vars.fd", "network": network
        });
        fs::write(folder.join("machine.json"), settings.to_string()).unwrap();
    }

    /// One machine and its copies, one of which is a copy of a copy.
    fn make_six(&self) -> Vec<String> {
        self.make("base", "windows", json!({ "mode": "nat" }), b"disk");
        let mut ids = vec!["base".to_owned()];
        for number in 1..=COPIES {
            let of = if number == COPIES { ids[1].clone() } else { "base".to_owned() };
            ids.push(duplicate(&self.machines(), &of, &format!("Copy {number}"), false).unwrap());
        }
        ids
    }

    fn find(&self, id: &str) -> Machine {
        store::find(&self.machines(), id).unwrap()
    }

    fn launch(&self, id: &str) -> Launch {
        self.find(id).launch.unwrap()
    }

    fn agent(&self) -> Agent {
        Agent::new(Config {
            machines: self.machines(),
            qemu: None,
            native_vmm: Some(support::vmm_binary(&self.0)),
            rmhost: None,
            pvg_host: Some(support::graphics_process(&self.0)),
            share: None,
            vdec: None,
            install: Default::default(),
            signed: false,
            shutdown_timeout: Duration::from_millis(1500),
            second_press_after: Duration::from_millis(300),
            start_timeout: Duration::from_secs(20),
        })
    }

    /// `guesthouse-vm`, which has to go well.
    fn cli(&self, words: &[&str]) -> String {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cli::run_cli_with_io(&self.machines(), &words, &mut out, &mut err, false);
        assert_eq!(code, 0, "{words:?}: {}", String::from_utf8_lossy(&err));
        String::from_utf8(out).unwrap()
    }

    /// `guesthouse-vm`, expected to refuse with a non-zero exit code.
    fn cli_err(&self, words: &[&str]) -> String {
        let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cli::run_cli_with_io(&self.machines(), &words, &mut out, &mut err, false);
        assert_ne!(code, 0, "expected failure for {words:?}, got stdout: {}", String::from_utf8_lossy(&out));
        String::from_utf8(err).unwrap()
    }
}

fn assert_all_differ<T: Eq + Hash + std::fmt::Debug>(what: &str, all: &[T]) {
    assert_eq!(all.iter().collect::<HashSet<_>>().len(), all.len(), "{what}: {all:?}");
}

#[test]
fn six_machines_have_nothing_in_common_that_only_one_can_have() {
    let support = Support::new();
    let ids = support.make_six();
    assert_eq!(ids.len(), COPIES + 1);
    assert_all_differ("id", &ids);

    // Also verify a source carrying custom `frames` and `qmp` overrides does not leak them into copies.
    let custom_base = support.machines().join("custom-base");
    fs::create_dir_all(&custom_base).unwrap();
    for (file, bytes) in [("disk.img", b"disk".as_slice()), ("code.fd", b"code"), ("vars.fd", b"vars")] {
        fs::write(custom_base.join(file), bytes).unwrap();
    }
    fs::write(
        custom_base.join("machine.json"),
        json!({
            "name": "Custom Base", "kind": "windows", "cores": 2, "memory_mb": 512, "disk": "disk.img",
            "firmware_code": "code.fd", "firmware_vars": "vars.fd",
            "frames": "guesthouse.custom-override", "qmp": "/tmp/custom-override.sock"
        })
        .to_string(),
    )
    .unwrap();
    let custom_copy = duplicate(&support.machines(), "custom-base", "Custom Copy", false).unwrap();
    let custom_src_machine = support.find("custom-base");
    let custom_copy_machine = support.find(&custom_copy);
    assert_eq!(custom_src_machine.frames.as_deref(), Some("guesthouse.custom-override"));
    assert_eq!(custom_copy_machine.frames.as_deref(), Some(format!("guesthouse.{custom_copy}").as_str()));
    assert_ne!(custom_src_machine.frames, custom_copy_machine.frames);

    let launches: Vec<Launch> = ids.iter().map(|id| support.launch(id)).collect();
    let machines: Vec<Machine> = ids.iter().map(|id| support.find(id)).collect();
    assert_all_differ("run folder", &launches.iter().map(|launch| &launch.run_dir).collect::<Vec<_>>());
    assert_all_differ("disk", &launches.iter().map(|launch| &launch.disk).collect::<Vec<_>>());
    assert_all_differ("effective frames", &machines.iter().map(|m| m.frames.as_deref()).collect::<Vec<_>>());
    for ((id, launch), machine) in ids.iter().zip(&launches).zip(&machines) {
        assert_eq!(machine.frames.as_deref(), Some(format!("guesthouse.{id}").as_str()));
        assert_eq!(launch.frame_name, format!("guesthouse.{id}"));
        assert_eq!(launch.problem(), None);
        for socket in [GUEST_SOCKET, AGENT_V2_SOCKET_NAME] {
            let path = launch.run_dir.join(socket);
            assert!(path.as_os_str().len() <= MAX_SOCKET_PATH, "{}", path.display());
        }
    }

    let ports: Vec<u16> =
        ids.iter().map(|id| remote::set_enabled(&support.machines(), id, true).unwrap().unwrap()).collect();
    assert_all_differ("port", &ports);

    // What the VMM is told, so with the default address for a machine that has none of its own.
    let macs: Vec<String> = launches.iter().map(|launch| value_of(&args_of(launch), "--mac")).collect();
    assert_all_differ("MAC address", &macs);
}

#[test]
fn a_new_copy_minds_the_addresses_of_every_machine() {
    let support = Support::new();
    support.make("base", "linux", json!({ "mode": "nat", "mac": "52:54:00:00:00:01" }), b"disk");
    for number in 0..20 {
        duplicate(&support.machines(), "base", &format!("Copy {number}"), false).unwrap();
    }
    let all = store::list(&support.machines()).unwrap().machines;
    let macs: Vec<String> = all.into_iter().map(|machine| machine.network.mac.unwrap()).collect();
    assert_eq!(macs.len(), 21);
    assert_all_differ("MAC address", &macs);
}

fn ask(agent: &Agent, line: &Value) -> Response {
    serde_json::from_str(&agent.handle(&line.to_string())).unwrap()
}

/// Waits until the agent says that they are all in that state, at the same time.
fn wait_for_all(agent: &Agent, ids: &[String], state: &str) {
    let until = Instant::now() + WAIT;
    loop {
        let listed = ask(agent, &json!({ "v": 1, "id": 1, "op": "list" })).machines.unwrap();
        let there = listed.iter().filter(|one| ids.contains(&one.machine) && one.state == state).count();
        if there == ids.len() {
            return;
        }
        assert!(Instant::now() < until, "only {there} got to {state}: {listed:?}");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_agent_runs_all_six_at_once() {
    let support = Support::new();
    let ids = support.make_six();
    let agent = support.agent();
    let each = |op: &str| {
        for id in &ids {
            let answer = ask(&agent, &json!({ "v": 1, "id": 1, "op": op, "machine": id }));
            assert!(answer.ok, "{op} {id}: {answer:?}");
        }
    };
    each("start");
    wait_for_all(&agent, &ids, "running");
    let pids: Vec<String> =
        ids.iter().map(|id| fs::read_to_string(support.launch(id).run_dir.join(PID_FILE)).unwrap()).collect();
    assert_all_differ("process", &pids);
    each("shutdown");
    wait_for_all(&agent, &ids, "off");
}

#[test]
fn only_memory_limits_how_many_run() {
    let running = |count: usize| -> Vec<Running> {
        (0..count).map(|number| Running { name: format!("vm{number}"), memory_mb: 4096 }).collect()
    };
    let problem = |count: usize, host_mb: i64| {
        let check = Check::Memory {
            machine: "next".into(),
            wanted_mb: 4096,
            host_mb,
            running: running(count),
            give_back: false,
        };
        judge(&check)["problem"].clone()
    };
    for count in [1, 5, 6, 20, 200] {
        let just_enough = (count as i64 + 1) * 4096 + TIGHT_LEFTOVER_MB;
        assert!(problem(count, just_enough).is_null(), "{count} run");
        let short = problem(count, just_enough - 1);
        assert_eq!(short["key"], "not_enough_memory", "{count} run");
        assert_eq!(short["running_mb"], count as i64 * 4096);
    }
}

fn is_apfs(path: &Path) -> bool {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: plain old data, for which all zeros is a value.
    let mut found: libc::statfs = unsafe { mem::zeroed() };
    // SAFETY: the path ends with a nul, and the call fills in what it is given.
    assert_eq!(unsafe { libc::statfs(path.as_ptr(), &raw mut found) }, 0);
    found.f_fstypename.iter().zip(b"apfs\0").all(|(have, want)| *have as u8 == *want)
}

/// What `path` holds that no other file shares, asked of the volume as `snapshots::clone` does, which is
/// private to the crate. `None` where the volume doesn't say.
fn private_bytes(path: &Path) -> Option<u64> {
    #[repr(C)]
    struct Reply {
        length: u32,
        returned: libc::attribute_set_t,
        private_size: libc::off_t,
    }
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: both are plain old data, for which all zeros is a value.
    let (mut asked, mut reply): (libc::attrlist, Reply) = unsafe { (mem::zeroed(), mem::zeroed()) };
    asked.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
    asked.commonattr = libc::ATTR_CMN_RETURNED_ATTRS;
    asked.forkattr = libc::ATTR_CMNEXT_PRIVATESIZE;
    // SAFETY: the path ends with a nul, and the reply is as large as is said.
    let done = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&raw mut asked).cast(),
            (&raw mut reply).cast(),
            size_of::<Reply>(),
            libc::FSOPT_ATTR_CMN_EXTENDED | libc::FSOPT_NOFOLLOW,
        )
    };
    let is_given = done == 0 && reply.returned.forkattr & libc::ATTR_CMNEXT_PRIVATESIZE != 0;
    is_given.then(|| u64::try_from(reply.private_size).unwrap())
}

/// Bytes that no volume leaves out or packs, so all of them are on the disk.
fn written_disk() -> Vec<u8> {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()
    };
    (0..512 * 1024).flat_map(|_| next()).collect()
}

/// Checks that `clone` shares all of `original`, and that what is written to it stays there.
fn assert_is_a_clone(clone: &Path, original: &Path, bytes: &[u8]) {
    const CHANGED: usize = 1024 * 1024;
    assert_ne!(clone, original);
    assert!(fs::read(clone).unwrap() == bytes, "{} is no copy", clone.display());
    let is_apfs = is_apfs(clone);
    if is_apfs {
        assert_eq!(private_bytes(clone), Some(0), "{} was copied, not cloned", clone.display());
    }
    let file = OpenOptions::new().write(true).open(clone).unwrap();
    file.write_all_at(&vec![0xA5; CHANGED], CHANGED as u64).unwrap();
    file.sync_all().unwrap();
    assert!(fs::read(original).unwrap() == bytes, "the original changed too");
    if is_apfs {
        let own = private_bytes(clone).unwrap();
        assert!((CHANGED as u64..bytes.len() as u64).contains(&own), "{own} bytes of its own");
    }
}

#[test]
fn copies_and_throwaway_runs_share_the_disk_until_they_write() {
    let support = Support::new();
    let bytes = written_disk();
    assert_eq!(bytes.len(), 4 * 1024 * 1024);
    support.make("base", "linux", json!({ "mode": "nat" }), &bytes);
    let original = support.launch("base").disk;

    let copy = duplicate_with_options(&support.machines(), "base", "Copy", true, false).unwrap();
    // The run comes first: its disk is a clone of the copy's, which is still as it was.
    let mut launch = support.launch(&copy);
    let copied = launch.disk.clone();
    throwaway::prepare_run(&support.find(&copy), &mut launch, false).unwrap();
    assert!(launch.disk.starts_with(launch.run_dir.join(throwaway::RUN_COPY_DIR)));
    assert_is_a_clone(&launch.disk, &copied, &bytes);
    assert_is_a_clone(&copied, &original, &bytes);
}

#[test]
fn only_a_copy_that_was_to_delete_itself_does() {
    let support = Support::new();
    support.make("base", "linux", json!({ "mode": "nat" }), b"disk");
    let machines = support.machines();
    for deletes_itself in [false, true] {
        let name = format!("Copy {deletes_itself}");
        let id = duplicate_with_options(&machines, "base", &name, true, deletes_itself).unwrap();
        let copy = support.find(&id);
        assert!(copy.throwaway);
        assert_eq!(copy.delete_when_stopped, deletes_itself);
        let mut launch = support.launch(&id);
        throwaway::prepare_run(&copy, &mut launch, false).unwrap();
        throwaway::cleanup_after_stop(&machines, &id, &launch.run_dir, true);
        assert!(!launch.run_dir.join(throwaway::RUN_COPY_DIR).exists());
        assert_eq!(machines.join(&id).exists(), !deletes_itself);
    }
    assert!(duplicate_with_options(&machines, "base", "Neither", false, true).is_err());
    assert_eq!(store::list(&machines).unwrap().machines.len(), 2);

    // The same by the command, where one flag used to stand for both.
    support.cli(&["duplicate", "base", "--name", "Kept", "--throwaway"]);
    support.cli(&["duplicate", "base", "--name", "Gone", "--throwaway", "--delete-when-stopped"]);
    let marks =
        ["kept", "gone"].map(|id| support.find(id)).map(|one| (one.throwaway, one.delete_when_stopped));
    assert_eq!(marks, [(true, false), (true, true)]);
}

/// What `guesthouse-vmm` is started with.
fn args_of(launch: &Launch) -> Vec<String> {
    vmm::native::command_args(launch, &launch.run_dir, None, launch.bus_services)
}

fn value_of(args: &[String], flag: &str) -> String {
    let mut pairs = args.windows(2).filter(|pair| pair[0] == flag);
    let value = pairs.next().unwrap_or_else(|| panic!("no {flag}: {args:?}"))[1].clone();
    assert!(pairs.next().is_none(), "{flag} twice: {args:?}");
    value
}

fn with_everything_of_nat() -> Value {
    json!({
        "mode": "nat", "mac": "52:54:00:00:00:02", "only_through": "utun4", "only_through_dns": "10.0.0.1",
        "only_through_ipv6": true, "forwards": [{ "protocol": "tcp", "host": 48022, "guest": 22 }]
    })
}

#[test]
fn a_machine_without_a_network_still_has_its_agents_port() {
    for kind in ["linux", "windows"] {
        for word in ["off", "none"] {
            let support = Support::new();
            support.make("vm", kind, with_everything_of_nat(), b"disk");
            assert_eq!(value_of(&args_of(&support.launch("vm")), "--hostfwd"), "tcp:48022:22");

            // Switching directly while NAT forwards and VPN pinning exist must fail and preserve them.
            let refused = support.cli_err(&["set", "vm", "network", word]);
            assert!(refused.contains("Port forwarding") && refused.contains("VPN"), "{refused}");
            let kept = support.find("vm").network;
            assert_eq!(kept.mode, NetworkMode::Nat);
            assert_eq!(kept.forwards.len(), 1);
            assert_eq!(kept.only_through.as_deref(), Some("utun4"));
            assert_eq!(kept.only_through_dns.as_deref(), Some("10.0.0.1"));
            assert!(kept.only_through_ipv6);

            // Clearing NAT-only settings explicitly lets the switch proceed cleanly.
            support.cli(&["forward", "vm", "remove", "tcp", "48022", "22"]);
            support.cli(&["set", "vm", "only-through", "off"]);
            support.cli(&["set", "vm", "network", word]);
            let network = support.find("vm").network;
            assert_eq!(network.mode, NetworkMode::None);
            assert!(network.forwards.is_empty());
            assert_eq!(network.only_through, None);
            assert_eq!(
                network.mac.as_deref(),
                Some("52:54:00:00:00:02"),
                "it is for when there is one again"
            );

            let launch = support.launch("vm");
            let args = args_of(&launch);
            assert_eq!(value_of(&args, "--no-net"), "1");
            assert_eq!(value_of(&args, "--require-sandbox"), "1");
            let socket = launch.run_dir.join(GUEST_SOCKET);
            let port = format!("com.ruxn.guesthouse.agent.v2={}", socket.display());
            assert_eq!(value_of(&args, "--virtio-serial-session-port"), port);
            for flag in ["--net-helper-sock", "--mac", "--hostfwd", "--net-guestfwd", "--mtu"] {
                assert!(!args.iter().any(|arg| arg == flag), "{kind} has {flag}: {args:?}");
            }

            // Round-trip back to NAT keeps MAC intact.
            support.cli(&["set", "vm", "network", "nat"]);
            let restored = support.find("vm").network;
            assert_eq!(restored.mode, NetworkMode::Nat);
            assert_eq!(restored.mac.as_deref(), Some("52:54:00:00:00:02"));
        }
    }
}

#[test]
fn mode_switch_requires_explicit_clearing_of_nat_settings_before_bridged() {
    let support = Support::new();
    let mut network = with_everything_of_nat();
    network["bridge_interface"] = "en0".into();
    support.make("vm", "linux", network, b"disk");

    let refused = support.cli_err(&["set", "vm", "network", "bridged"]);
    assert!(refused.contains("Port forwarding") && refused.contains("VPN"), "{refused}");
    assert_eq!(support.find("vm").network.mode, NetworkMode::Nat);
    assert_eq!(support.find("vm").network.only_through.as_deref(), Some("utun4"));

    support.cli(&["forward", "vm", "remove", "tcp", "48022", "22"]);
    support.cli(&["set", "vm", "only-through", "off"]);
    support.cli(&["set", "vm", "network", "bridged"]);
    let bridged = support.find("vm").network;
    assert_eq!((bridged.mode, bridged.bridge_interface.as_deref()), (NetworkMode::Bridged, Some("en0")));
    assert_eq!(bridged.mac.as_deref(), Some("52:54:00:00:00:02"));

    // Round-trip back to NAT keeps bridge interface and MAC intact.
    support.cli(&["set", "vm", "network", "nat"]);
    let nat = support.find("vm").network;
    assert_eq!((nat.mode, nat.bridge_interface.as_deref()), (NetworkMode::Nat, Some("en0")));
    assert_eq!(nat.mac.as_deref(), Some("52:54:00:00:00:02"));
}

/// The broker's side of one command, which prints what it was asked to run.
fn answer_one(listener: &UnixListener) {
    let mut stream = listener.accept().unwrap().0;
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let (mut decoder, mut received) = (V2FrameDecoder::new(), Vec::new());
    let open = loop {
        let mut left = &received[..];
        let frame = decoder.next_frame(&mut left).unwrap();
        received = left.to_vec();
        if let Some(frame) = frame {
            break frame;
        }
        let mut piece = [0; 4096];
        let read = stream.read(&mut piece).unwrap();
        assert_ne!(read, 0, "the client left");
        received.extend_from_slice(&piece[..read]);
    };
    assert_eq!(open.kind, FrameType::Open);
    let OpenKind::Exec(asked) = decode_open_v2(&open.payload).unwrap() else { panic!("not a command") };
    let result = ExecResultPayload { exit_code: Some(0), ..Default::default() };
    let result = encode_exec_result_v2(&result).unwrap();
    for (kind, payload) in [(FrameType::Stdout, asked.command.as_bytes()), (FrameType::Result, &result)] {
        stream.write_all(&encode_frame(kind, open.stream_id, payload).unwrap()).unwrap();
    }
}

#[test]
fn a_command_gets_to_a_machine_without_a_network() {
    for kind in ["linux", "windows"] {
        let support = Support::new();
        support.make("vm", kind, json!({ "mode": "none" }), b"disk");
        let machine = support.find("vm");
        let run_dir = support.launch("vm").run_dir;
        store::make_run_folder_private(&run_dir).unwrap();
        // This process stands in for the machine's.
        let me = process::identify(std::process::id() as i32).unwrap();
        process::write_file(&run_dir.join(PID_FILE), &me).unwrap();

        let socket = run_dir.join(AGENT_V2_SOCKET_NAME);
        let listener = UnixListener::bind(&socket).unwrap();
        let style = if kind == "windows" { GuestPathStyle::Windows } else { GuestPathStyle::Posix };
        let connectors = [
            AgentSockConnector::new(support.machines(), machine),
            AgentSockConnector::for_socket(socket, style),
        ];
        let broker = thread::spawn(move || (0..2).for_each(|_| answer_one(&listener)));
        for connector in connectors {
            assert_eq!(connector.path_style(), style);
            let command = ExecOpen {
                command: "whoami".into(),
                args: Vec::new(),
                cwd: None,
                env: Vec::new(),
                admin: false,
                unprivileged: false,
                desktop: false,
                stdin: false,
                timeout_ms: Some(10_000),
                lens: None,
            };
            let kept = Output::Kept { limit: 1024 };
            let result = run_exec(&connector, command, kept, &ExecOptions::default());
            assert_eq!(
                (result.exit_code(), result.stdout.as_str()),
                (Some(0), "whoami"),
                "{:?}",
                result.message
            );
        }
        broker.join().unwrap();
    }
}

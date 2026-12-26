//! What a guest does to its shared folder works in the jail of the folder's server, on the socket of the
//! native backend and on a connection of QEMU's alike, and the server is in that jail.
#![cfg(target_os = "linux")]

#[path = "../../../shared/vmm/src/skipped.rs"]
mod skipped;

use guesthouse_app_core::testing::Scratch;
use guesthouse_jail::Support;
use std::fs;
use std::io::{IoSliceMut, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

const KEY: &str = "abc123";
/// More than any buffer on the way holds.
const BIG: usize = 5 << 20;

/// How the guest's connections come to the server.
enum Way {
    /// Every one to a server beside this program, which ends with it.
    Socket(PathBuf, Child),
    Channel(Mutex<UnixStream>, Child),
    /// Each to a server of its own, as QEMU's user network starts it.
    Qemu(Mutex<Vec<Child>>),
}

struct Shared {
    folder: Scratch,
    access: &'static str,
    way: Way,
}

const SERVER: &str = env!("CARGO_BIN_EXE_guesthouse-share");
/// What a session usually starts its programs with.
const USUAL_HANDLES: u32 = 1024;

fn command(program: &str, folder: &Scratch, access: &str) -> Command {
    let mut command = Command::new(program);
    command.env("SHARE", folder.path("shared")).env("SHARE_KEY", KEY).env("SHARE_ACCESS", access);
    command
}

/// The folder on the native channel, from a server that may have this many handles at first.
fn on_channel(folder: Scratch, access: &'static str, handles: u32) -> Shared {
    let (net, server) = UnixStream::pair().unwrap();
    net.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut program = command("sh", &folder, access)
        .args(["-c", &format!("ulimit -S -n {handles} && exec \"$@\""), "sh", SERVER])
        .args(["--serve", "", &std::process::id().to_string()])
        .stdin(Stdio::from(OwnedFd::from(server)))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    program.stdout.as_mut().unwrap().read_exact(&mut [0]).expect("the server is set up");
    Shared { folder, access, way: Way::Channel(Mutex::new(net), program) }
}

/// Whether the channel has a connection by then.
fn offers(net: &UnixStream, within: Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let within = Timespec::try_from(within).unwrap();
    poll(&mut [PollFd::new(net, PollFlags::IN)], Some(&within)).unwrap() == 1
}

/// The channel's next connection, which the server doesn't know to be taken until it is told.
fn taken(net: &UnixStream) -> UnixStream {
    use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
    let mut space = [std::mem::MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let mut data = [0];
    recvmsg(net, &mut [IoSliceMut::new(&mut data)], &mut control, RecvFlags::CMSG_CLOEXEC).unwrap();
    assert_eq!(data, *b"+");
    let Some(RecvAncillaryMessage::ScmRights(mut fds)) = control.drain().next() else {
        panic!("no connection");
    };
    let stream = UnixStream::from(fds.next().unwrap());
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream
}

/// The same folder on the native channel, a named listener and QEMU.
fn all_ways(access: &'static str) -> [Shared; 3] {
    [0, 1, 2].map(|way| {
        let folder = Scratch::new();
        folder.write("shared/notes.txt", "for the guest");
        folder.write("shared/big", vec![b'b'; BIG]);
        if way == 0 {
            return on_channel(folder, access, USUAL_HANDLES);
        }
        if way == 1 {
            return Shared { folder, access, way: Way::Qemu(Mutex::default()) };
        }
        let socket = folder.path("share.sock");
        let mut program = command(SERVER, &folder, access)
            .arg("--socket")
            .arg(&socket)
            .args(["--", "sh", "-c", "echo started; exec cat"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        program.stdout.as_mut().unwrap().read_exact(&mut [0; 8]).unwrap();
        Shared { folder, access, way: Way::Socket(socket, program) }
    })
}

impl Drop for Shared {
    fn drop(&mut self) {
        let programs = match &mut self.way {
            Way::Socket(_, program) | Way::Channel(_, program) => std::slice::from_mut(program),
            Way::Qemu(servers) => servers.get_mut().unwrap(),
        };
        for program in programs {
            let _ = program.kill();
            let _ = program.wait();
        }
    }
}

impl Shared {
    fn path(&self, name: &str) -> PathBuf {
        self.folder.path("shared").join(name)
    }

    /// A connection of the guest's, and the server's pid.
    fn connect(&self) -> (UnixStream, u32) {
        let servers = match &self.way {
            Way::Channel(net, program) => {
                let mut net = net.lock().unwrap();
                let stream = taken(&net);
                net.write_all(b"+").unwrap();
                return (stream, program.id());
            }
            Way::Socket(socket, _) => {
                let stream = UnixStream::connect(socket).unwrap();
                let pid = rustix::net::sockopt::socket_peercred(&stream).unwrap().pid;
                return (stream, pid.as_raw_nonzero().get().unsigned_abs());
            }
            Way::Qemu(servers) => servers,
        };
        let (stream, theirs) = UnixStream::pair().unwrap();
        let end = || Stdio::from(OwnedFd::from(theirs.try_clone().unwrap()));
        let mut server = command(SERVER, &self.folder, self.access);
        let server = server.stdin(end()).stdout(end()).stderr(end()).spawn().unwrap();
        let pid = server.id();
        servers.lock().unwrap().push(server);
        (stream, pid)
    }

    /// The status of the answer to one request, and its body.
    fn ask(&self, method: &str, name: &str, headers: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let (mut stream, _) = self.connect();
        let length = body.len();
        let head = format!(
            "{method} /{KEY}/{name} HTTP/1.1\r\nHost: 10.0.2.4\r\nConnection: close\r\n{headers}\
             Content-Length: {length}\r\n\r\n"
        );
        stream.write_all(&[head.as_bytes(), body].concat()).unwrap();
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer).unwrap();
        let end = answer.windows(4).position(|four| four == b"\r\n\r\n").expect("a whole head") + 4;
        let status = std::str::from_utf8(&answer[9..12]).unwrap().parse().unwrap();
        (status, answer.split_off(end))
    }

    fn does(&self, method: &str, name: &str, headers: &str, body: &[u8]) -> u16 {
        self.ask(method, name, headers, body).0
    }
}

fn to(name: &str) -> String {
    format!("Destination: http://10.0.2.4/{KEY}/{name}\r\n")
}

/// What Windows sends after it has copied a file.
const TIMES: &[u8] = br#"<?xml version="1.0"?><D:propertyupdate xmlns:D="DAV:" xmlns:Z="urn:schemas-microsoft-com:"><D:set><D:prop><Z:Win32LastModifiedTime>Fri, 13 Feb 2009 23:31:30 GMT</Z:Win32LastModifiedTime></D:prop></D:set></D:propertyupdate>"#;

fn listed(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(folder).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

#[test]
fn a_guest_can_do_all_it_does_to_a_folder_it_may_change() {
    for shared in all_ways("read-write") {
        let big = vec![b'n'; BIG];
        assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG);
        assert_eq!(shared.ask("GET", "notes.txt", "Range: bytes=4-6\r\n", b""), (206, b"the".to_vec()));
        assert_eq!(shared.does("PUT", "new", "", &big), 201);
        assert_eq!(fs::read(shared.path("new")).unwrap(), big);
        assert_eq!(shared.does("PUT", "new", "", b"shorter"), 204);
        assert_eq!(fs::read(shared.path("new")).unwrap(), b"shorter");

        assert_eq!(shared.does("LOCK", "fresh", "", b""), 201);
        assert_eq!(shared.does("LOCK", "fresh", "", b""), 200);
        assert_eq!(shared.does("UNLOCK", "fresh", "", b""), 204);
        assert_eq!(shared.does("MKCOL", "one", "", b""), 201);
        assert_eq!(shared.does("MOVE", "fresh", &to("one/fresh"), b""), 201);
        assert_eq!(shared.does("COPY", "big", &to("one/big"), b""), 201);
        assert_eq!(shared.does("COPY", "one", &to("two"), b""), 201);
        assert_eq!(fs::read(shared.path("two/big")).unwrap().len(), BIG);
        assert_eq!(shared.does("MOVE", "two", &to("one/two"), b""), 201);
        assert_eq!(shared.does("PROPFIND", "one", "Depth: 1\r\n", b""), 207);

        for name in ["new", "one"] {
            assert_eq!(shared.does("PROPPATCH", name, "", TIMES), 207);
        }
        assert_eq!(shared.does("DELETE", "one/two", "", b""), 204);
        assert_eq!(shared.does("DELETE", "new", "", b""), 204);
        assert_eq!(listed(&shared.path("")), ["big", "notes.txt", "one"]);
        assert_eq!(listed(&shared.path("one")), ["big", "fresh"]);
    }
}

#[test]
fn a_file_keeps_the_times_the_guest_gives_it() {
    for shared in all_ways("read-write") {
        assert_eq!(shared.does("PROPPATCH", "notes.txt", "", TIMES), 207);
        let modified = fs::metadata(shared.path("notes.txt")).unwrap().modified().unwrap();
        assert_eq!(modified, UNIX_EPOCH + Duration::from_secs(1_234_567_890));
    }
}

#[test]
fn a_guest_can_read_a_folder_it_may_only_read_and_changes_nothing() {
    for shared in all_ways("read-only") {
        assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG);
        assert_eq!(shared.does("PROPFIND", "", "Depth: 1\r\n", b""), 207);
        assert_eq!(shared.does("LOCK", "notes.txt", "", b""), 200);
        for (method, headers) in
            [("PUT", ""), ("DELETE", ""), ("PROPPATCH", ""), ("MOVE", &to("x")), ("COPY", &to("x"))]
        {
            assert_eq!(shared.does(method, "notes.txt", headers, b""), 403, "{method}");
        }
        assert_eq!(shared.does("MKCOL", "x", "", b""), 403);
        assert_eq!(shared.does("LOCK", "x", "", b""), 403);
        assert_eq!(listed(&shared.path("")), ["big", "notes.txt"]);
    }
}

/// More than one worker at once, whose memory the C library then keeps apart.
#[test]
fn a_burst_of_connections_is_served() {
    for shared in all_ways("read-only") {
        std::thread::scope(|scope| {
            for _ in 0..40 {
                scope.spawn(|| assert_eq!(shared.ask("GET", "big", "", b"").1.len(), BIG));
            }
        });
    }
}

#[test]
fn a_channel_s_server_started_with_few_handles_gets_itself_more() {
    let folder = Scratch::new();
    folder.write("shared/a/b/c/notes.txt", "for the guest");
    let shared = on_channel(folder, "read-only", 32);
    let Way::Channel(net, _) = &shared.way else { unreachable!() };
    let mut net = net.lock().unwrap();
    let mut waiting = Vec::new();
    while offers(&net, Duration::ZERO) {
        waiting.push(taken(&net));
    }
    assert!(waiting.len() > 32, "{} connections wait", waiting.len());
    for stream in &mut waiting {
        net.write_all(b"+").unwrap();
        write!(stream, "GET /{KEY}/a/b/c/notes.txt HTTP/1.1\r\nHost: 10.0.2.4\r\nConnection: close\r\n\r\n")
            .unwrap();
    }
    for mut stream in waiting {
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 200") && answer.ends_with("for the guest"), "{answer}");
    }
}

#[test]
fn a_channel_s_server_out_of_handles_serves_who_waits_and_gets_new_ones_later() {
    use rustix::process::{Pid, Resource, getrlimit, prlimit};
    let folder = Scratch::new();
    folder.write("shared/notes.txt", "for the guest");
    let shared = on_channel(folder, "read-only", USUAL_HANDLES);
    let Way::Channel(net, program) = &shared.way else { unreachable!() };
    let pid = Pid::from_child(program);
    // Once it serves, it has raised its limit for the last time.
    assert_eq!(shared.does("OPTIONS", "", "", b""), 200);
    // It keeps what it has open and gets nothing more.
    let mut few = getrlimit(Resource::Nofile);
    few.current = Some(3);
    let before = prlimit(Some(pid), Resource::Nofile, few).unwrap();

    let mut served = 0;
    while offers(&net.lock().unwrap(), Duration::from_millis(500)) {
        // This needs no file.
        assert_eq!(shared.does("OPTIONS", "", "", b""), 200, "after {served}");
        served += 1;
        assert!(served < 200, "it still makes new ones");
    }
    assert!(served > 1, "{served}");

    prlimit(Some(pid), Resource::Nofile, before).unwrap();
    for _ in 0..80 {
        assert_eq!(shared.ask("GET", "notes.txt", "", b"").0, 200);
    }
}

#[test]
fn whoever_answers_a_guest_is_in_the_filter() {
    if let Some(refusal) = Support::probe().refusal() {
        skipped::skipped(refusal);
        return;
    }
    for access in ["read-only", "read-write"] {
        for shared in all_ways(access) {
            let (mut stream, pid) = shared.connect();
            stream
                .write_all(format!("GET /{KEY}/notes.txt HTTP/1.1\r\nHost: 10.0.2.4\r\n\r\n").as_bytes())
                .unwrap();
            stream.read_exact(&mut [0; 8]).unwrap();
            let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let says = |name, value| status.lines().any(|line| line.split_whitespace().eq([name, value]));
            assert!(says("Seccomp:", "2") && says("NoNewPrivs:", "1"), "{status}");
            // Root may look at any program.
            if !rustix::process::geteuid().is_root() {
                let refused = fs::read(format!("/proc/{pid}/environ")).unwrap_err();
                assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied, "the folder's key is in it");
            }
        }
    }
}

//! A broker with a guest that does only what its test says.

// Each test program has a copy of this and uses a part of it.
#![allow(dead_code)]

use guesthouse_agent_broker::{Broker, BrokerConfig, BrokerHandle};
use guesthouse_agent_proto::{
    CLIENT_STREAM_ID, ExecResult, FEATURE_CP_DIR, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN,
    FEATURE_EXEC_UNPRIVILEGED, FEATURE_LENS_CAPTURE, Frame, FrameType, Hello, LensMode, LensOpen,
    OpenRequest, PROTOCOL_VERSION, STREAM_CONTROL, WireError, read_frame, write_frame,
};
use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

pub const WINDOW: usize = 256 * 1024;
/// How long something may take that has to happen.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// How long it has to be quiet for nothing more to come.
pub const QUIET: Duration = Duration::from_millis(300);

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub fn temp_socket(name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("gh-broker-{name}-{}-{n}.sock", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

/// What a guest from before `exec_unprivileged` names.
pub const OLD_FEATURES: [&str; 3] = ["exec", "cp_in", "cp_out"];
/// What a guest from before `exec_desktop` names.
pub const NO_DESKTOP: [&str; 4] = ["exec", "cp_in", "cp_out", FEATURE_EXEC_UNPRIVILEGED];
/// What a guest from before `exec_stdin` names.
pub const NO_STDIN: [&str; 5] = ["exec", "cp_in", "cp_out", FEATURE_EXEC_UNPRIVILEGED, FEATURE_EXEC_DESKTOP];
/// What a guest from before `cp_dir` names.
pub const NO_CP_DIR: [&str; 6] =
    ["exec", "cp_in", "cp_out", FEATURE_EXEC_UNPRIVILEGED, FEATURE_EXEC_DESKTOP, FEATURE_EXEC_STDIN];
/// What a guest of today names, and one thing that no broker knows.
pub const NEW_FEATURES: [&str; 8] = [
    "exec",
    "cp_in",
    "cp_out",
    FEATURE_EXEC_UNPRIVILEGED,
    FEATURE_EXEC_DESKTOP,
    FEATURE_EXEC_STDIN,
    FEATURE_CP_DIR,
    "made_up",
];
/// What a Windows guest with Lens capture names, plus one unknown feature.
pub const LENS_FEATURES: [&str; 9] = [
    "exec",
    "cp_in",
    "cp_out",
    FEATURE_EXEC_UNPRIVILEGED,
    FEATURE_EXEC_DESKTOP,
    FEATURE_EXEC_STDIN,
    FEATURE_CP_DIR,
    FEATURE_LENS_CAPTURE,
    "made_up",
];

/// Takes the broker's HELLO, and gives the number of its session.
pub fn next_hello(guest: &mut UnixStream) -> u64 {
    let hello = read_frame(guest).unwrap();
    assert_eq!((hello.frame_type, hello.stream_id), (FrameType::Hello, STREAM_CONTROL));
    hello.decode_json::<Hello>().unwrap().session.unwrap()
}

/// An older guest knows neither `exec_unprivileged` nor the session's number, and a newer one both.
pub fn answer_hello(guest: &mut UnixStream, features: &[&str]) {
    let session = next_hello(guest);
    let is_newer = features.contains(&FEATURE_EXEC_UNPRIVILEGED);
    write_frame(guest, &hello_of(features, is_newer.then_some(session))).unwrap();
}

/// An older guest's answer, and also what its agent says that finds a session it doesn't know.
pub fn guest_hello(features: &[&str]) -> Frame {
    hello_of(features, None)
}

pub fn hello_of(features: &[&str], session: Option<u64>) -> Frame {
    let hello = Hello {
        version: PROTOCOL_VERSION,
        features: features.iter().map(|feature| (*feature).to_owned()).collect(),
        max_streams: 32,
        initial_window: WINDOW as u32,
        session,
    };
    Frame::json(FrameType::Hello, STREAM_CONTROL, &hello).unwrap()
}

/// The broker, and the guest's end of its connection.
pub fn start(name: &str) -> (BrokerHandle, End) {
    start_with(BrokerConfig::new(temp_socket(name)))
}

pub fn start_with(config: BrokerConfig) -> (BrokerHandle, End) {
    start_with_guest(config, &OLD_FEATURES)
}

/// With a guest that names these features.
pub fn start_with_guest(config: BrokerConfig, features: &'static [&'static str]) -> (BrokerHandle, End) {
    let (host, mut guest) = UnixStream::pair().unwrap();
    let guest = thread::spawn(move || {
        answer_hello(&mut guest, features);
        guest
    });
    let broker = Broker::start_unix(config, host).unwrap();
    (broker, End::new(guest.join().unwrap()))
}

/// One end of a connection to the broker: a client's or the guest's.
pub struct End(pub UnixStream);

impl End {
    pub fn new(stream: UnixStream) -> Self {
        #[cfg(target_os = "macos")]
        {
            use std::os::fd::AsRawFd;
            let size: libc::c_int = 256 * 1024;
            // Match the broker's socket buffer size; Darwin defaults Unix sockets to 8 KiB.
            unsafe {
                let _ = libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVBUF,
                    (&raw const size).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
                let _ = libc::setsockopt(
                    stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&raw const size).cast(),
                    size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }
        stream.set_read_timeout(Some(PATIENCE)).unwrap();
        stream.set_write_timeout(Some(PATIENCE)).unwrap();
        Self(stream)
    }

    pub fn client(broker: &BrokerHandle) -> Self {
        Self::new(UnixStream::connect(broker.socket_path()).unwrap())
    }

    /// A client that has sent its OPEN.
    pub fn asking(broker: &BrokerHandle, request: &OpenRequest) -> Self {
        let mut client = Self::client(broker);
        client.open(request);
        client
    }

    pub fn open(&mut self, request: &OpenRequest) {
        self.write(&Frame::json(FrameType::Open, CLIENT_STREAM_ID, request).unwrap());
    }

    pub fn write(&mut self, frame: &Frame) {
        write_frame(&mut self.0, frame).unwrap();
    }

    pub fn send(&mut self, kind: FrameType, stream_id: u32, payload: &[u8]) {
        self.write(&Frame::new(kind, stream_id, payload.to_vec()));
    }

    pub fn finish(&mut self, stream_id: u32) {
        let done = ExecResult { exit_code: Some(0), ..ExecResult::default() };
        self.write(&Frame::json(FrameType::Result, stream_id, &done).unwrap());
    }

    pub fn next(&mut self) -> Frame {
        read_frame(&mut self.0).unwrap()
    }

    /// The next frame, which has to be an OPEN, and its stream.
    pub fn next_open(&mut self) -> u32 {
        let frame = self.next();
        assert_eq!(frame.frame_type, FrameType::Open, "on stream {}", frame.stream_id);
        frame.stream_id
    }

    pub fn result(&mut self) -> serde_json::Value {
        let frame = self.next();
        assert_eq!((frame.frame_type, frame.stream_id), (FrameType::Result, CLIENT_STREAM_ID));
        frame.decode_json().unwrap()
    }

    /// All that comes until it is quiet or the connection is over: the types and the streams.
    pub fn until_quiet(&mut self) -> Vec<(FrameType, u32)> {
        self.frames_until_quiet().iter().map(|frame| (frame.frame_type, frame.stream_id)).collect()
    }

    pub fn frames_until_quiet(&mut self) -> Vec<Frame> {
        let timed = match self.0.set_read_timeout(Some(QUIET)) {
            Ok(()) => true,
            // On macOS, `setsockopt(SO_RCVTIMEO)` returns EINVAL after the peer has closed.
            Err(err) if cfg!(target_os = "macos") && err.kind() == ErrorKind::InvalidInput => false,
            Err(err) => panic!("set_read_timeout(QUIET): {err}"),
        };
        let frames = std::iter::from_fn(|| read_frame(&mut self.0).ok()).collect();
        if timed
            && let Err(err) = self.0.set_read_timeout(Some(PATIENCE))
            && !(cfg!(target_os = "macos") && err.kind() == ErrorKind::InvalidInput)
        {
            panic!("set_read_timeout(PATIENCE): {err}");
        }
        frames
    }

    /// Whether the other end closed the connection, once all that it said before was read.
    pub fn is_over(&mut self) -> bool {
        match read_frame(&mut self.0) {
            Err(WireError::Eof) => true,
            Err(WireError::Io(error)) => {
                matches!(error.kind(), ErrorKind::ConnectionReset | ErrorKind::BrokenPipe)
            }
            _ => false,
        }
    }
}

pub fn exec() -> OpenRequest {
    OpenRequest::Exec {
        argv: vec!["true".into()],
        cwd: None,
        env: BTreeMap::new(),
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: None,
        lens: None,
    }
}

/// One that must not have admin rights.
pub fn exec_unprivileged() -> OpenRequest {
    let OpenRequest::Exec { argv, cwd, env, admin, desktop, stdin, timeout_ms, lens, .. } = exec() else {
        unreachable!()
    };
    OpenRequest::Exec { argv, cwd, env, admin, unprivileged: true, desktop, stdin, timeout_ms, lens }
}

/// One for the desktop session.
pub fn exec_desktop() -> OpenRequest {
    let OpenRequest::Exec { argv, cwd, env, admin, unprivileged, stdin, timeout_ms, lens, .. } = exec()
    else {
        unreachable!()
    };
    OpenRequest::Exec { argv, cwd, env, admin, unprivileged, desktop: true, stdin, timeout_ms, lens }
}

/// One that streams standard input in DATA frames.
pub fn exec_stdin() -> OpenRequest {
    let OpenRequest::Exec { argv, cwd, env, admin, unprivileged, desktop, timeout_ms, lens, .. } = exec()
    else {
        unreachable!()
    };
    OpenRequest::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin: true, timeout_ms, lens }
}

/// One requesting Lens capture with `mode`.
pub fn exec_lens(mode: LensMode) -> OpenRequest {
    let OpenRequest::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, .. } = exec()
    else {
        unreachable!()
    };
    OpenRequest::Exec {
        argv,
        cwd,
        env,
        admin,
        unprivileged,
        desktop,
        stdin,
        timeout_ms,
        lens: Some(LensOpen { mode, ..LensOpen::default() }),
    }
}

pub fn cp_in() -> OpenRequest {
    OpenRequest::CpIn { path: "/tmp/file".into(), mode: None, size: None, recursive: false }
}

pub fn cp_in_dir() -> OpenRequest {
    OpenRequest::CpIn { path: "/tmp/dir".into(), mode: None, size: None, recursive: true }
}

pub fn cp_out_dir() -> OpenRequest {
    OpenRequest::CpOut { path: "/tmp/dir".into(), recursive: true }
}

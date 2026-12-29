//! What the log says of a channel that closes while the daemon sends on it.

#![cfg(target_os = "linux")]

use guesthouse_backend::Backend;
use guesthouse_backend_standin::{SparseMemory, StandIn};
use guesthouse_core::{Config, MemoryLimits, Session};
use guesthouse_daemon::router::Router;
use guesthouse_daemon::server::Server;
use guesthouse_messages::Command;
use guesthouse_messages::wire::set_u32;
use guesthouse_transport::{FrameFlags, FrameHeader, FrameKind};
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;
use std::{env, fs, process, thread};

struct Lines(Mutex<Vec<String>>);

impl log::Log for Lines {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        self.0.lock().unwrap().push(record.args().to_string());
    }

    fn flush(&self) {}
}

static LINES: Lines = Lines(Mutex::new(Vec::new()));

/// The tests here share one log, and each looks for lines of a channel that is its own.
fn listen() {
    let _ = log::set_logger(&LINES);
    log::set_max_level(log::LevelFilter::Info);
}

/// The guest's wait on one channel is answered on the other, where nobody reads any more.
#[test]
fn a_channel_that_closes_as_the_other_one_is_served_is_said_to_have_closed() {
    listen();
    let folder = env::temp_dir().join(format!("guesthouse-closing-other-{}", process::id()));
    let backend = StandIn::new();
    let limits = MemoryLimits::new(backend.facts(), None, 1 << 30);
    let session = Session::new(backend, SparseMemory::new(1 << 41), Config::new(limits));
    let mut server = Server::bind(&folder, Router::new(session)).unwrap();
    let global = UnixStream::connect(folder.join("global.sock")).unwrap();
    let mut vgpu = UnixStream::connect(folder.join("vgpu.sock")).unwrap();
    server.step(Some(Duration::from_secs(1))).unwrap();
    global.shutdown(Shutdown::Read).unwrap();
    let mut wait = vec![0; 0x38];
    set_u32(&mut wait, 16, Command::WaitOnCpu.to_wire());
    let (kind, flags) = (FrameKind::Inband, FrameFlags(0));
    let header = FrameHeader { payload_len: wait.len() as u32, kind, flags, transaction: 0 };
    vgpu.write_all(&[&header.encode()[..], &wait].concat()).unwrap();
    server.step(Some(Duration::from_secs(1))).unwrap();
    server.step(Some(Duration::from_millis(10))).unwrap();
    let lines = LINES.0.lock().unwrap();
    assert_eq!(lines.iter().filter(|line| *line == "Global: connection closed").count(), 1, "{lines:?}");
    drop(lines);
    fs::remove_dir_all(folder).unwrap();
}

/// As QEMU, which waits to write and doesn't read meanwhile.
#[test]
fn a_channel_that_closes_in_a_send_still_says_how_far_things_went() {
    listen();
    let folder = env::temp_dir().join(format!("guesthouse-closing-log-{}", process::id()));
    let backend = StandIn::new();
    let limits = MemoryLimits::new(backend.facts(), None, 1 << 30);
    let session = Session::new(backend, SparseMemory::new(1 << 41), Config::new(limits));
    let mut server = Server::bind(&folder, Router::new(session)).unwrap();
    let mut vgpu = UnixStream::connect(folder.join("vgpu.sock")).unwrap();
    server.step(Some(Duration::from_secs(1))).unwrap();
    let qemu = thread::spawn(move || {
        let mut frame = |command: Command, size: usize| {
            let mut message = vec![0; size];
            set_u32(&mut message, 16, command.to_wire());
            let (kind, flags) = (FrameKind::Inband, FrameFlags(1));
            let header = FrameHeader { payload_len: size as u32, kind, flags, transaction: 1 };
            vgpu.write_all(&[&header.encode()[..], &message].concat())
        };
        frame(Command::CreateDevice, 0x18)?;
        (0..1000).try_for_each(|_| frame(Command::CreateContext, 256 << 10))
    });
    while !qemu.is_finished() {
        server.step(Some(Duration::from_millis(10))).unwrap();
    }
    assert!(qemu.join().unwrap().is_err(), "the channel closed");
    server.step(Some(Duration::from_millis(10))).unwrap();
    let lines = LINES.0.lock().unwrap();
    let said = |part: &str| lines.iter().filter(|line| line.contains(part)).count();
    assert_eq!(said("waited while a send had no room"), 1, "{lines:?}");
    assert_ne!(said("the most this guest has had at once: 0 of"), 0, "{lines:?}");
    assert_eq!(said("Vgpu: connection closed"), 1, "{lines:?}");
    fs::remove_dir_all(folder).unwrap();
}

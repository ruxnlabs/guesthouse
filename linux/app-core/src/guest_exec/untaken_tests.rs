//! A copy whose OPEN nobody takes, as with a broker that stands still. It doesn't wait for ever.

use super::connect::GuestStream;
use super::copy::{run_cp_get, run_cp_put};
use super::v2_client_tests::{MockV2BrokerEnd, V2Connector, quick_cp};
use crate::testing::Scratch;
use guesthouse_guest_exec::{CpResult, ExecError, FrameType};
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

const STANDS_STILL: Duration = Duration::from_millis(250);
/// Far more than it may take.
const PATIENCE: Duration = Duration::from_secs(5);

/// A connection to the broker of a VM that may be paused.
struct ToVm {
    stream: UnixStream,
    runs: Arc<AtomicBool>,
}

impl Read for ToVm {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.read(into)
    }
}

impl Write for ToVm {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.stream.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl GuestStream for ToVm {
    fn set_timeouts(&self, read: Duration, write: Duration) -> io::Result<()> {
        self.stream.set_timeouts(read, write)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.stream.shutdown_both()
    }

    fn has_readable(&self) -> bool {
        self.stream.has_readable()
    }

    fn is_all_taken(&self) -> bool {
        self.stream.is_all_taken()
    }

    fn guest_runs(&self) -> bool {
        self.runs.load(Ordering::Acquire)
    }
}

/// Copies into the guest or out of it, and gives the broker's end and what the copy comes to.
fn copy(is_put: bool, runs: &Arc<AtomicBool>) -> (UnixStream, Receiver<(CpResult, Duration)>) {
    let (near, far) = UnixStream::pair().unwrap();
    let connector = V2Connector::new(ToVm { stream: near, runs: runs.clone() });
    let (done, ended) = channel();
    thread::spawn(move || {
        let scratch = Scratch::new();
        let file = if is_put { scratch.write("file", b"some of it") } else { scratch.path("new") };
        let file = file.to_str().unwrap();
        let mut options = quick_cp();
        options.timing.write = STANDS_STILL;
        let begun = Instant::now();
        let copied = if is_put {
            run_cp_put(&connector, file, "/guest/file", &options)
        } else {
            run_cp_get(&connector, "/guest/file", file, &options)
        };
        let _ = done.send((copied, begun.elapsed()));
    });
    (far, ended)
}

#[test]
fn a_copy_that_nobody_takes_ends_and_says_that_it_may_have_been_begun() {
    for is_put in [true, false] {
        let (_nobody_reads, ended) = copy(is_put, &Arc::new(AtomicBool::new(true)));
        let (copied, took) = ended.recv_timeout(PATIENCE).expect("it still waits");
        // What it asked for is still there for a broker that goes on.
        assert_eq!(copied.error, Some(ExecError::ConnectionLost), "{copied:?}");
        assert!(copied.message.as_deref().unwrap().contains("didn't take"), "{copied:?}");
        assert!(took >= STANDS_STILL, "{took:?}");
    }
}

#[test]
fn a_pause_of_the_vm_is_no_part_of_that_time() {
    for is_put in [true, false] {
        let runs = Arc::new(AtomicBool::new(false));
        let (broker, ended) = copy(is_put, &runs);
        assert_eq!(ended.recv_timeout(6 * STANDS_STILL).unwrap_err(), RecvTimeoutError::Timeout);
        runs.store(true, Ordering::Release);
        let mut broker = MockV2BrokerEnd::from_stream(broker);
        broker.read_open();
        if is_put {
            while !broker.next().payload.is_empty() {}
        } else {
            broker.send(FrameType::Data, b"some of it");
            broker.send(FrameType::Data, b"");
        }
        broker.send(FrameType::Result, br#"{"files":1,"bytes":10}"#);
        let (copied, _) = ended.recv_timeout(PATIENCE).unwrap();
        assert_eq!((copied.error, copied.bytes), (None, 10), "{copied:?}");
    }
}

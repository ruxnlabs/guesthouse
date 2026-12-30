use super::tests::{broker_and_guest, command, quick};
use super::*;
use guesthouse_guest_exec::{ExecError, ExecOpen, ExecResult, map_cli_exit_code};
use std::io::{self, ErrorKind, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Far more than a client may take to give up, and far less than a write that never ends.
const SOON: Duration = Duration::from_secs(20);

/// Runs a command that prints without end into `stdout`, and checks that it is gone in the guest too.
fn endless(stdout: LiveWriter, timeout_ms: Option<u64>, options: &ExecOptions) -> ExecResult {
    let (broker, guest, _port) = broker_and_guest(32);
    let open = ExecOpen { timeout_ms, ..command("flood", &[&u64::MAX.to_string()]) };
    let started = Instant::now();
    let output = Output::Live { stdout, stderr: Box::new(io::sink()) };
    let result = run_exec(&*broker, open, output, options);
    assert!(started.elapsed() < SOON, "it took {:?}", started.elapsed());
    super::mock::wait_until("nothing runs", || guest.running() == 0);
    assert_eq!(guest.killed(), 1);
    result
}

/// A real pipe that nobody reads and nobody closes, so the write into it never comes back.
#[test]
fn output_that_nobody_reads_holds_up_no_timeout() {
    let (reader, writer) = io::pipe().unwrap();
    let result = endless(Box::new(writer), Some(30), &quick());
    assert_eq!(map_cli_exit_code(&result), (124, None), "{result:?}");
    drop(reader);
}

#[test]
fn output_that_nobody_reads_holds_up_no_cancel() {
    let (reader, writer) = io::pipe().unwrap();
    let options = quick();
    let cancel = options.cancel.clone();
    let ctrl_c = thread::spawn(move || {
        // By then the pipe is full. If it weren't, the test would still hold.
        thread::sleep(Duration::from_millis(200));
        cancel.store(true, Ordering::Relaxed);
    });
    let result = endless(Box::new(writer), None, &options);
    assert_eq!(map_cli_exit_code(&result), (130, None), "{result:?}");
    ctrl_c.join().unwrap();
    drop(reader);
}

/// Answers each write by its number, starting at 1.
struct Answers<F> {
    writes: Arc<AtomicUsize>,
    answer: F,
}

impl<F: FnMut(usize, &[u8]) -> io::Result<usize>> Write for Answers<F> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (self.answer)(self.writes.fetch_add(1, Ordering::Relaxed) + 1, bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn answers<F>(answer: F) -> (Arc<AtomicUsize>, LiveWriter)
where
    F: FnMut(usize, &[u8]) -> io::Result<usize> + Send + 'static,
{
    let writes = Arc::new(AtomicUsize::new(0));
    (writes.clone(), Box::new(Answers { writes, answer }))
}

/// Sets the flag on the third write, and answers that one with `answer`.
fn cancels_on_the_third(
    cancel: &Arc<AtomicBool>,
    answer: impl Fn() -> io::Result<usize> + Send + 'static,
) -> (Arc<AtomicUsize>, LiveWriter) {
    let cancel = cancel.clone();
    answers(move |number, bytes| match number {
        // A signal that wasn't Ctrl+C changes nothing.
        1 => Err(ErrorKind::Interrupted.into()),
        2 => Ok(bytes.len()),
        _ => {
            cancel.store(true, Ordering::Relaxed);
            answer()
        }
    })
}

#[test]
fn nothing_is_written_again_after_a_cancel() {
    let interrupted = || Err(ErrorKind::Interrupted.into());
    let no_room = || Err(ErrorKind::WouldBlock.into());
    let in_part = || Ok(1);
    for answer in [interrupted as fn() -> io::Result<usize>, no_room, in_part] {
        let options = quick();
        let (writes, stdout) = cancels_on_the_third(&options.cancel, answer);
        let result = endless(stdout, None, &options);
        assert_eq!((result.error(), writes.load(Ordering::Relaxed)), (Some(ExecError::Cancelled), 3));
    }
}

/// One that takes a byte now and then does take something, but it never gets anywhere.
#[test]
fn a_writer_that_never_takes_a_piece_whole_holds_up_no_timeout() {
    let (_, no_room) = answers(|_, _| Err(ErrorKind::WouldBlock.into()));
    let (_, trickles) = answers(|_, _| {
        thread::sleep(Duration::from_millis(1));
        Ok(1)
    });
    for stdout in [no_room, trickles] {
        let result = endless(stdout, Some(30), &quick());
        assert_eq!(result.error(), Some(ExecError::Timeout), "{result:?}");
    }
}

#[test]
fn a_writer_that_has_room_again_gets_the_rest() {
    let text = Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = text.clone();
    let (_, stdout) = answers(move |number, bytes| {
        if number % 2 == 1 {
            return Err(ErrorKind::WouldBlock.into());
        }
        kept.lock().unwrap().push(bytes[0]);
        Ok(1)
    });
    let (broker, _guest, _port) = broker_and_guest(32);
    let output = Output::Live { stdout, stderr: Box::new(io::sink()) };
    let result = run_exec(&*broker, command("say", &["in parts"]), output, &quick());
    assert_eq!((result.exit_code(), &text.lock().unwrap()[..]), (Some(0), &b"in parts"[..]));
}

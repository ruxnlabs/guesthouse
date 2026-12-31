//! How the thread that sees a command through is reached by the others.

use guesthouse_guest_exec::ExecError;
use guesthouse_guest_exec::messages::is_eof_data;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

/// Why a command has to end before it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// The host asked for it, and waits for the RESULT.
    Cancelled,
    /// The session is over, so nobody hears of this command any more.
    SessionOver,
}

impl Stop {
    /// What the RESULT says, if there is one.
    pub fn error(self) -> ExecError {
        match self {
            Self::Cancelled => ExecError::Cancelled,
            Self::SessionOver => ExecError::ConnectionLost,
        }
    }
}

/// A word that something changed. It is for one waiting thread, and one that comes before the wait
/// isn't lost.
#[derive(Default)]
pub struct Wake {
    raised: Mutex<bool>,
    changed: Condvar,
}

impl Wake {
    pub fn raise(&self) {
        *lock(&self.raised) = true;
        self.changed.notify_all();
    }

    /// Waits for the word and takes it back, or until it is `until`.
    pub fn wait(&self, until: Option<Instant>) {
        let mut raised = lock(&self.raised);
        while !*raised {
            raised = match until.map(|until| until.saturating_duration_since(Instant::now())) {
                None => self.changed.wait(raised).unwrap_or_else(PoisonError::into_inner),
                Some(left) if left.is_zero() => return,
                Some(left) => {
                    self.changed.wait_timeout(raised, left).unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
        *raised = false;
    }
}

/// What came for a copy into the guest, or for a command's input, and wasn't taken yet.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Input {
    /// Never more than there was credit for.
    pub bytes: Vec<u8>,
    /// The file or the input ends with these bytes. It is only said once.
    pub is_whole: bool,
}

/// Gathers a file's or an input's bytes until they are taken.
#[derive(Default)]
pub struct Arriving {
    input: Input,
    /// The file's end was here.
    is_over: bool,
}

impl Arriving {
    /// What is said after the file's end belongs to nothing.
    pub fn add(&mut self, bytes: &[u8]) {
        if !self.is_over {
            self.input.bytes.extend_from_slice(bytes);
            self.is_over = is_eof_data(bytes);
            self.input.is_whole = self.is_over;
        }
    }

    /// All that came since the last call.
    pub fn take(&mut self) -> Input {
        std::mem::take(&mut self.input)
    }
}

/// How much of a command's input is with its worker, which says when it is dealt with. The worker is the
/// user's, so its word only counts for what it was sent.
#[derive(Default)]
pub struct WithWorker(Mutex<WorkerBytes>);

#[derive(Default)]
struct WorkerBytes {
    /// Bytes whose DATA send to the worker already completed, awaiting acknowledgement.
    confirmed: usize,
    /// Bytes currently in flight in `pipe.send(Data)`, awaiting acknowledgement.
    sending: usize,
    /// Bytes acknowledged while `pipe.send(Data)` was still in flight; released to the host only
    /// once `finish_sending` confirms the send succeeded.
    deferred: usize,
}

impl WithWorker {
    /// Reserves bytes immediately before sending a DATA frame to the worker so a fast worker can
    /// acknowledge them before `send` returns, while keeping host credit withheld until `send` succeeds.
    pub fn begin_sending(&self, bytes: usize) {
        lock(&self.0).sending += bytes;
    }

    /// Commits a reservation after `send` succeeded and returns any deferred bytes that were already
    /// acknowledged while `send` was in flight.
    pub fn finish_sending(&self, bytes: usize) -> u32 {
        let mut there = lock(&self.0);
        let unacked = there.sending.min(bytes);
        there.sending -= unacked;
        there.confirmed += unacked;
        let release = std::mem::take(&mut there.deferred);
        u32::try_from(release).unwrap_or(u32::MAX)
    }

    /// Discards a reservation and any unconfirmed acknowledgements after `send` failed.
    pub fn abort_sending(&self, bytes: usize) {
        let mut there = lock(&self.0);
        there.sending = there.sending.saturating_sub(bytes);
        there.deferred = 0;
    }

    /// The worker says that it dealt with so many. Returns `None` on protocol violation, or
    /// `Some(grantable_now)` with only the already-confirmed portion ready for host credit.
    pub fn dealt_with(&self, bytes: u32) -> Option<u32> {
        if bytes == 0 {
            return None;
        }
        let mut there = lock(&self.0);
        let n = bytes as usize;
        let total = there.confirmed.saturating_add(there.sending);
        if n > total {
            return None;
        }
        let from_confirmed = n.min(there.confirmed);
        let from_sending = n - from_confirmed;
        there.confirmed -= from_confirmed;
        there.sending -= from_sending;
        there.deferred += from_sending;
        Some(from_confirmed as u32)
    }
}

#[derive(Default)]
pub struct Control {
    /// Raised when credit or input came or the command has to stop, and by whoever else has a word for
    /// the thread.
    pub wake: Wake,
    stop: Mutex<Option<Stop>>,
    credit: Mutex<u32>,
    arriving: Mutex<Arriving>,
}

impl Control {
    pub fn stopped(&self) -> Option<Stop> {
        *lock(&self.stop)
    }

    /// The end of the session outranks a CANCEL, as nobody waits for the output then.
    pub fn stop(&self, why: Stop) {
        let mut stop = lock(&self.stop);
        if *stop != Some(Stop::SessionOver) {
            *stop = Some(why);
        }
        drop(stop);
        self.wake.raise();
    }

    /// The host gave credit, which is to go on to the command's worker.
    pub fn granted(&self, bytes: u32) {
        let mut credit = lock(&self.credit);
        // The session let it in, so all of it together is no more than a window holds.
        *credit = credit.saturating_add(bytes);
        drop(credit);
        self.wake.raise();
    }

    /// The host sent a piece of a copy's file or of a command's input, or the end of it.
    pub fn give(&self, bytes: &[u8]) {
        lock(&self.arriving).add(bytes);
        self.wake.raise();
    }

    /// What came of the file or the input since the last call.
    pub fn take_input(&self) -> Input {
        lock(&self.arriving).take()
    }

    /// The credit that came since the last call.
    pub fn take_credit(&self) -> u32 {
        std::mem::take(&mut *lock(&self.credit))
    }
}

const TRY_LOCK_POLL: Duration = Duration::from_millis(10);

/// Nothing guarded so is left half done by a panic, so the lock stays good after one.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Acquires `mutex` via non-blocking retries until `deadline`, recovering poisoned locks like [`lock`].
/// Returns `None` if the lock remains contended past `deadline`.
pub fn try_lock_until<T>(mutex: &Mutex<T>, deadline: Option<Instant>) -> Option<MutexGuard<'_, T>> {
    loop {
        match mutex.try_lock() {
            Ok(guard) => return Some(guard),
            Err(TryLockError::Poisoned(err)) => return Some(err.into_inner()),
            Err(TryLockError::WouldBlock) => {
                let remaining = match deadline {
                    Some(until) => until.saturating_duration_since(Instant::now()),
                    None => TRY_LOCK_POLL,
                };
                if remaining.is_zero() {
                    return None;
                }
                thread::sleep(remaining.min(TRY_LOCK_POLL));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_word_that_came_before_the_wait_counts_once() {
        let wake = Wake::default();
        wake.raise();
        wake.wait(None);
        let until = Instant::now() + Duration::from_millis(30);
        wake.wait(Some(until));
        assert!(Instant::now() >= until, "it was taken back by the first wait");
    }

    #[test]
    fn the_sessions_end_outranks_a_cancel_in_either_order() {
        let control = Control::default();
        control.stop(Stop::Cancelled);
        assert_eq!(control.stopped(), Some(Stop::Cancelled));
        control.stop(Stop::SessionOver);
        control.stop(Stop::Cancelled);
        assert_eq!(control.stopped(), Some(Stop::SessionOver));
    }

    #[test]
    fn a_files_end_is_said_once_and_nothing_comes_after_it() {
        let control = Control::default();
        let taken = |bytes: &[u8], is_whole| Input { bytes: bytes.to_vec(), is_whole };
        control.give(b"ab");
        control.give(b"c");
        assert_eq!(control.take_input(), taken(b"abc", false));
        control.give(b"d");
        control.give(b"");
        control.give(b"e");
        assert_eq!(control.take_input(), taken(b"d", true));
        control.give(b"");
        assert_eq!(control.take_input(), taken(b"", false));
    }

    #[test]
    fn a_worker_has_dealt_with_no_more_than_it_was_sent() {
        let there = WithWorker::default();
        assert_eq!(there.dealt_with(1), None);
        there.begin_sending(5);
        assert_eq!(there.finish_sending(5), 0);
        there.begin_sending(3);
        assert_eq!(there.finish_sending(3), 0);
        assert_eq!(there.dealt_with(0), None);
        assert_eq!(there.dealt_with(9), None);
        assert_eq!(there.dealt_with(u32::MAX), None);
        assert_eq!(there.dealt_with(6), Some(6));
        assert_eq!(there.dealt_with(3), None);
        assert_eq!(there.dealt_with(2), Some(2));
        assert_eq!(there.dealt_with(1), None);

        // Ack arriving during a send that later aborts releases only the already-confirmed part.
        there.begin_sending(4);
        assert_eq!(there.finish_sending(4), 0);
        there.begin_sending(10);
        assert_eq!(there.dealt_with(12), Some(4));
        there.abort_sending(10);
        assert_eq!(there.dealt_with(1), None);

        // Fast worker acknowledging mid-send gets the deferred portion once finish_sending runs.
        there.begin_sending(4);
        assert_eq!(there.finish_sending(4), 0);
        there.begin_sending(6);
        assert_eq!(there.dealt_with(7), Some(4));
        assert_eq!(there.finish_sending(6), 3);
        assert_eq!(there.dealt_with(4), None);
        assert_eq!(there.dealt_with(3), Some(3));
        assert_eq!(there.dealt_with(1), None);
    }

    #[test]
    fn credit_adds_up_until_it_is_taken() {
        let control = Control::default();
        control.granted(3);
        control.granted(4);
        assert_eq!((control.take_credit(), control.take_credit()), (7, 0));
    }

    #[test]
    fn try_lock_until_bounds_contention_and_recovers_poisoned_locks() {
        use std::sync::Arc;

        // Free lock succeeds immediately even if deadline is already reached.
        let free = Mutex::new(42u32);
        assert_eq!(*try_lock_until(&free, Some(Instant::now())).unwrap(), 42);

        // Held lock returns None within budget instead of blocking indefinitely.
        let held = Arc::new(Mutex::new(()));
        let _guard = held.lock().unwrap();
        let held_for_thread = Arc::clone(&held);
        let started = Instant::now();
        let timed_out = thread::spawn(move || {
            try_lock_until(&held_for_thread, Some(Instant::now() + Duration::from_millis(60))).is_none()
        })
        .join()
        .unwrap();
        let elapsed = started.elapsed();
        assert!(timed_out, "contended mutex must time out at deadline");
        assert!(elapsed >= Duration::from_millis(45), "timed out too early: {elapsed:?}");
        assert!(elapsed < Duration::from_millis(600), "exceeded bounded wait budget: {elapsed:?}");
        drop(_guard);

        // Contended lock released before deadline is acquired cleanly.
        let releasing = Arc::new(Mutex::new(1u32));
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let releasing_for_thread = Arc::clone(&releasing);
        let holder = thread::spawn(move || {
            let mut guard = releasing_for_thread.lock().unwrap();
            let _ = locked_tx.send(());
            thread::sleep(Duration::from_millis(35));
            *guard = 99;
        });
        locked_rx.recv().unwrap();
        let acquired = try_lock_until(&releasing, Some(Instant::now() + Duration::from_secs(2)));
        assert_eq!(*acquired.expect("lock released before deadline must succeed"), 99);
        holder.join().unwrap();

        // Poisoned mutex is recovered instead of panicking.
        let poisoned = Arc::new(Mutex::new(0u32));
        let poisoned_for_thread = Arc::clone(&poisoned);
        let _ = thread::spawn(move || {
            let mut guard = poisoned_for_thread.lock().unwrap();
            *guard = 7;
            panic!("intentional poison");
        })
        .join();
        assert_eq!(*try_lock_until(&poisoned, Some(Instant::now() + Duration::from_secs(1))).unwrap(), 7);
    }
}

//! A controller's buffer counts cannot tell us whether ProcessTrace has
//! called us for a particular event. Leave a run subscribed until each
//! consumer has crossed the end of that run in its own event stream.

use super::etw_parse::SessionLostQuery;
use crate::exec::control::lock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

pub const KERNEL_SESSION_NAME: &str = "GuesthouseLensKernel";
pub const GPU_SESSION_NAME: &str = "GuesthouseLensGpu";
pub const RENDER_SESSION_NAME: &str = "GuesthouseLensRender";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stream {
    Render,
    Gpu,
    Kernel,
}

impl Stream {
    pub fn name(self) -> &'static str {
        match self {
            Self::Render => RENDER_SESSION_NAME,
            Self::Gpu => GPU_SESSION_NAME,
            Self::Kernel => KERNEL_SESSION_NAME,
        }
    }

    pub fn keyword(self) -> u64 {
        match self {
            Self::Render => 1,
            Self::Gpu => 2,
            Self::Kernel => 0,
        }
    }
}

struct Notice {
    stream: Stream,
    at: Instant,
    delivery: Delivery,
}

#[derive(Clone, Copy)]
enum Delivery {
    Seen,
    Drained,
    Stopped,
}

impl Delivery {
    fn when_ended(ok: bool) -> Self {
        if ok { Self::Drained } else { Self::Stopped }
    }
}

struct Watch {
    stream: Stream,
    after: u64,
    marker: bool,
    receiver: Weak<Sender<Notice>>,
}

#[derive(Default)]
struct State {
    watches: Vec<Watch>,
    ended: Option<bool>,
}

#[derive(Default)]
pub struct Progress {
    // The usual case, including every kernel context switch, is one
    // comparison. Only the first later record needs to wake a waiter.
    after: AtomicU64,
    state: Mutex<State>,
}

impl Progress {
    fn watch(&self, watch: Watch) {
        let mut state = lock(&self.state);
        if let Some(ok) = state.ended {
            if let Some(tx) = watch.receiver.upgrade() {
                let _ = tx.send(Notice {
                    stream: watch.stream,
                    at: Instant::now(),
                    delivery: Delivery::when_ended(ok),
                });
            }
            return;
        }
        state.watches.retain(|w| w.receiver.strong_count() > 0);
        state.watches.push(watch);
        self.arm(&state);
    }

    fn arm(&self, state: &State) {
        let earliest = state.watches.iter().filter(|w| !w.marker).map(|w| w.after).min();
        self.after.store(earliest.unwrap_or(0), Ordering::Release);
    }

    pub fn observe(&self, qpc: u64, marker: bool) {
        if !marker {
            let after = self.after.load(Ordering::Acquire);
            if after == 0 || qpc <= after {
                return;
            }
        }
        let mut state = lock(&self.state);
        state.watches.retain(|w| {
            let Some(tx) = w.receiver.upgrade() else { return false };
            if qpc <= w.after || (w.marker && !marker) {
                return true;
            }
            let _ = tx.send(Notice { stream: w.stream, at: Instant::now(), delivery: Delivery::Seen });
            false
        });
        self.arm(&state);
    }

    // A concurrent last lease may have stopped and drained this session.
    pub fn ended(&self, ok: bool) {
        let mut state = lock(&self.state);
        state.ended = Some(ok);
        for w in state.watches.drain(..) {
            if let Some(tx) = w.receiver.upgrade() {
                let _ = tx.send(Notice {
                    stream: w.stream,
                    at: Instant::now(),
                    delivery: Delivery::when_ended(ok),
                });
            }
        }
        self.arm(&state);
    }
}

struct Pending {
    stream: Stream,
    marker: bool,
    done: Option<Notice>,
}

pub struct Drain {
    start: Instant,
    tx: Arc<Sender<Notice>>,
    rx: Receiver<Notice>,
    pending: Vec<Pending>,
}

impl Drain {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { start: Instant::now(), tx: Arc::new(tx), rx, pending: Vec::new() }
    }

    pub fn watch(&mut self, stream: Stream, progress: &Progress, after: u64, marker: bool) {
        self.pending.push(Pending { stream, marker, done: None });
        progress.watch(Watch { stream, after, marker, receiver: Arc::downgrade(&self.tx) });
    }

    pub fn wait(self, lost: &mut SessionLostQuery, advance: impl FnMut(&[Stream], bool)) {
        self.wait_for(Duration::from_millis(500), lost, advance);
    }

    fn wait_for(
        mut self,
        budget: Duration,
        lost: &mut SessionLostQuery,
        mut advance: impl FnMut(&[Stream], bool),
    ) {
        let deadline = self.start + budget;
        // A later buffer may release records still waiting in the time
        // merge. On the first retry also advance quiet processors.
        let mut retries = [25, 75, 175, 325, 450].into_iter().peekable();
        let mut attempts = 0;
        loop {
            let waiting: Vec<_> =
                self.pending.iter().filter(|p| p.done.is_none()).map(|p| p.stream).collect();
            if waiting.is_empty() {
                break;
            }
            let now = Instant::now();
            let next =
                retries.peek().map_or(deadline, |&ms| self.start + Duration::from_millis(ms)).min(deadline);
            // Even at the deadline, take every acknowledgment already queued.
            if let Ok(seen) = self.rx.recv_timeout(next.saturating_duration_since(now)) {
                if seen.at <= deadline
                    && let Some(p) = self.pending.iter_mut().find(|p| p.stream == seen.stream)
                {
                    p.done = Some(seen);
                }
            } else if next == deadline || Instant::now() >= deadline {
                break;
            } else {
                advance(&waiting, attempts == 0);
                attempts += 1;
                retries.next();
            }
        }

        let mut times = Vec::new();
        for p in self.pending {
            let name = p.stream.name();
            let by = if p.marker { "marker" } else { "QPC" };
            let elapsed = p.done.as_ref().map_or(budget, |n| n.at.duration_since(self.start)).as_millis();
            let delivery = p.done.map(|n| n.delivery);
            let result = match delivery {
                Some(Delivery::Seen) => "seen",
                Some(Delivery::Drained) => "drained on stop",
                Some(Delivery::Stopped) => "stopped",
                None => "timeout",
            };
            times.push(format!("{:?} {elapsed} ms ({by}, {result})", p.stream));
            if matches!(delivery, None | Some(Delivery::Stopped)) {
                let note =
                    format!("Windows did not confirm delivery of {name} events before the capture ended");
                if p.stream == Stream::Render {
                    lost.notes.push(note);
                } else {
                    lost.errors.push(note);
                }
            }
        }
        if !times.is_empty() {
            lost.timing = Some(format!("ETW delivery after {attempts} retries, {}", times.join(", ")));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Stream::{Gpu, Kernel, Render};
    use super::*;
    use crate::exec::lens::correlate::RawCapture;

    #[test]
    fn only_a_later_marker_can_release_a_driver_session() {
        let render = Progress::default();
        let mut run = Drain::new();
        run.watch(Render, &render, 100, true);
        render.observe(98, true);
        render.observe(100, true);
        render.observe(101, false);
        assert!(run.rx.try_recv().is_err());
        let mut capture = RawCapture::default();
        capture.admit(77, 51, 52, 1_000);
        let mut lost = SessionLostQuery::default();
        run.wait(&mut lost, |waiting, _| {
            assert_eq!(waiting, [Render]);
            // ProcessTrace releases the fault from the previous buffer,
            // then calls us for the agent's marker.
            capture.driver_fault(77, 99, &[1, 1, 1, 0, 0, 0, 0]);
            render.observe(102, true);
        });
        assert_eq!(capture.faults.0["left_out"].count, 1);
        assert!(lost.notes.is_empty() && lost.errors.is_empty());
        assert!(lost.timing.unwrap().contains("(marker, seen)"));
    }

    #[test]
    fn a_stalled_kernel_does_not_hide_the_other_consumers() {
        let (render, gpu, kernel) = (Progress::default(), Progress::default(), Progress::default());
        let mut run = Drain::new();
        run.watch(Render, &render, 100, true);
        run.watch(Gpu, &gpu, 110, true);
        run.watch(Kernel, &kernel, 120, false);
        let mut lost = SessionLostQuery::default();
        let mut rounds = Vec::new();
        run.wait_for(Duration::from_millis(290), &mut lost, |waiting, every_cpu| {
            rounds.push(waiting.to_vec());
            kernel.observe(120, false);
            if every_cpu {
                gpu.observe(131, true);
            } else {
                render.observe(140, true);
            }
        });
        assert_eq!(rounds[0], [Render, Gpu, Kernel]);
        assert_eq!(rounds[1], [Render, Kernel]);
        assert_eq!(rounds[2], [Kernel]);
        assert!(lost.notes.is_empty());
        assert_eq!(lost.errors.len(), 1);
        assert!(lost.errors[0].contains(KERNEL_SESSION_NAME));
        let times = lost.timing.unwrap();
        assert_eq!(times.matches("(marker, seen)").count(), 2);
        assert!(times.contains("Kernel 290 ms (QPC, timeout)"));
    }

    #[test]
    fn overlapping_runs_on_one_consumer_observe_their_own_boundaries() {
        let progress = Progress::default();
        let (mut first, mut second) = (Drain::new(), Drain::new());
        first.watch(Render, &progress, 20, true);
        second.watch(Render, &progress, 40, true);
        progress.observe(30, true);
        assert!(second.rx.try_recv().is_err());
        let mut lost = SessionLostQuery::default();
        first.wait(&mut lost, |_, _| panic!("the first run is drained"));
        second.wait(&mut lost, |_, _| progress.observe(41, true));
        assert!(lost.notes.is_empty() && lost.errors.is_empty());
    }

    #[test]
    fn a_run_whose_events_all_came_has_no_note_on_how_long_that_took() {
        let (render, mut run) = (Progress::default(), Drain::new());
        run.watch(Render, &render, 10, true);
        render.ended(true);
        let mut lost = SessionLostQuery::default();
        run.wait(&mut lost, |_, _| panic!("it ended"));
        assert!(lost.timing.is_some());
        let mut raw = RawCapture::default();
        lost.report(&mut raw);
        assert!(raw.drain_timing.is_none() && raw.etw_errors.is_empty());
    }

    #[test]
    fn a_clean_stop_counts_and_only_an_unconfirmed_driver_is_optional() {
        let (render, gpu, kernel) = (Progress::default(), Progress::default(), Progress::default());
        let mut run = Drain::new();
        run.watch(Render, &render, 10, true);
        run.watch(Gpu, &gpu, 20, true);
        run.watch(Kernel, &kernel, 30, false);
        render.ended(false);
        gpu.ended(true);
        kernel.observe(31, false);
        let mut lost = SessionLostQuery::default();
        run.wait(&mut lost, |_, _| panic!("all consumers answered"));
        let mut raw = RawCapture::default();
        lost.report(&mut raw);
        assert!(!raw.etw_blind);
        assert_eq!(raw.etw_errors.len(), 1);
        assert!(raw.etw_errors[0].contains(RENDER_SESSION_NAME));
        assert!(raw.drain_timing.unwrap().contains("(marker, stopped)"));
    }

    #[test]
    fn abandoned_waiters_do_not_accumulate_on_a_quiet_stream() {
        let progress = Progress::default();
        for n in 1..=1_000 {
            let mut run = Drain::new();
            run.watch(Gpu, &progress, n, false);
            assert_eq!(lock(&progress.state).watches.len(), 1);
        }
        progress.observe(1001, false);
        assert!(lock(&progress.state).watches.is_empty());
        assert_eq!(progress.after.load(Ordering::Acquire), 0);
    }
}

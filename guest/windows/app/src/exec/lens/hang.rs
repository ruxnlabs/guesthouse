//! Whether a command stands still, and what its threads did then. The [worker](super::worker) takes their
//! stacks.

use super::report::{HangReport, make_event_id};
use guesthouse_guest_exec::ExecError;
use guesthouse_lens_capture::strict_own_frame;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// Sustained wall-clock window with `< 1 ms` CPU progress before declaring a 0%-CPU stall.
pub const STALL_WINDOW: Duration = Duration::from_millis(2000);
/// Minimum CPU progress (in 100-nanosecond ticks = 1 ms) that resets the stall timer.
pub const MIN_CPU_PROGRESS_100NS: u64 = 10_000;

/// Portable 0%-CPU stall detector driven by `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION` totals.
#[derive(Debug, Default)]
pub struct StallDetector {
    anchor: Option<(Instant, u64)>,
    fired: bool,
}

impl StallDetector {
    /// Observes `(now, total_user_plus_kernel_100ns, child_alive)`. Returns `true` once when
    /// CPU progress stays below [`MIN_CPU_PROGRESS_100NS`] for at least [`STALL_WINDOW`].
    pub fn observe(&mut self, now: Instant, total_cpu_100ns: u64, child_alive: bool) -> bool {
        if self.fired || !child_alive {
            if !child_alive {
                self.anchor = None;
            }
            return false;
        }
        match self.anchor {
            None => {
                self.anchor = Some((now, total_cpu_100ns));
                false
            }
            Some((since, base_cpu)) => {
                if total_cpu_100ns.saturating_sub(base_cpu) >= MIN_CPU_PROGRESS_100NS {
                    self.anchor = Some((now, total_cpu_100ns));
                    false
                } else if now.saturating_duration_since(since) >= STALL_WINDOW {
                    self.fired = true;
                    true
                } else {
                    false
                }
            }
        }
    }
}

/// One captured thread stack entry used to construct canonical `hang.stacks` event data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedThread {
    pub pid: u32,
    pub proc_name: String,
    pub tid: u32,
    pub frames: Vec<String>,
}

/// Constructs canonical `hang.stacks` event `data` along with `(total_threads, primary_own_frame)`
/// so `lens-recorder` and `lens summary` report `captured: true` and thread metadata cleanly.
pub fn build_hang_event_data(trigger: &str, captured: &[CapturedThread]) -> (Value, u32, Option<String>) {
    let mut total_threads: u32 = 0;
    let mut own_code_thread_count: u32 = 0;
    let mut system_only_thread_count: u32 = 0;
    let mut primary_own: Option<String> = None;
    let mut fallback_leaf: Option<String> = None;
    let mut thread_entries = Vec::with_capacity(captured.len());

    // Those in the command's own code come first, as the end of the list is what an event that is too long
    // loses.
    let (own, system): (Vec<_>, Vec<_>) =
        captured.iter().partition(|thread| strict_own_frame(&thread.frames).is_some());
    for th in own.into_iter().chain(system) {
        total_threads = total_threads.saturating_add(1);
        let thread_own = strict_own_frame(&th.frames);
        if let Some(ref own) = thread_own {
            own_code_thread_count = own_code_thread_count.saturating_add(1);
            if primary_own.is_none() {
                primary_own = Some(own.clone());
            }
        } else {
            system_only_thread_count = system_only_thread_count.saturating_add(1);
            if fallback_leaf.is_none() {
                fallback_leaf = th.frames.iter().map(|f| f.trim()).find(|f| !f.is_empty()).map(str::to_owned);
            }
        }
        thread_entries.push(json!({
            "os_tid": format!("{}", th.tid),
            "tid": th.tid,
            "pid": th.pid,
            "proc": th.proc_name,
            "first_own_frame": thread_own,
            "frames": th.frames,
        }));
    }

    let event_data = json!({
        "captured": true,
        "trigger": trigger,
        "thread_count": total_threads,
        "own_code_thread_count": own_code_thread_count,
        "system_only_thread_count": system_only_thread_count,
        "threads": thread_entries,
    });
    (event_data, total_threads, primary_own.or(fallback_leaf))
}

/// What the run says of these threads, or nothing if there are none.
fn hang_report(trigger: &str, threads: &[CapturedThread], ts_ns: u64) -> Option<HangReport> {
    let first = threads.first()?;
    let (event_data, count, own_frame) = build_hang_event_data(trigger, threads);
    Some(HangReport {
        event_id: make_event_id(),
        ts_ns,
        threads: count,
        own_frame,
        pid: Some(first.pid),
        proc_name: Some(first.proc_name.clone()),
        event_data,
    })
}

/// Why the threads were looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// The command did nothing for [`STALL_WINDOW`]. That is no hang yet, as it may well wait for something.
    Stall,
    /// The command's time is nearly up.
    PreTimeout,
}

impl Trigger {
    fn word(self) -> &'static str {
        match self {
            Self::Stall => "cpu_zero_stall",
            Self::PreTimeout => "pre_timeout",
        }
    }
}

/// The snapshots of one run. They are taken beside it and come in when they are ready.
#[derive(Debug, Default)]
pub struct Snapshots {
    pending: u32,
    stall: Option<HangReport>,
    pre_timeout: Option<HangReport>,
}

impl Snapshots {
    /// One was asked for.
    pub fn asked(&mut self) {
        self.pending += 1;
    }

    /// The answer to one that was asked for is here, with these threads or none.
    pub fn came(&mut self, trigger: Trigger, threads: &[CapturedThread], ts_ns: u64) {
        self.pending = self.pending.saturating_sub(1);
        let report = hang_report(trigger.word(), threads, ts_ns);
        match trigger {
            Trigger::Stall => self.stall = report,
            Trigger::PreTimeout => self.pre_timeout = report,
        }
    }

    /// Whether one is still to come that a command which ended like this has a use for.
    pub fn is_waited_for(&self, error: Option<ExecError>) -> bool {
        self.pending > 0 && ended_from_outside(error)
    }

    /// The one that says most of a command that ended like this. One that ended by itself didn't hang, however
    /// long it did nothing before.
    pub fn of_the_end(self, error: Option<ExecError>) -> Option<HangReport> {
        self.pre_timeout.or(self.stall).filter(|_| ended_from_outside(error))
    }
}

fn ended_from_outside(error: Option<ExecError>) -> bool {
    matches!(error, Some(ExecError::Timeout | ExecError::Cancelled))
}

/// Computes the pre-timeout hang snapshot lead time, strictly clamped to `< timeout_ms / 2`.
/// Returns `None` when no timeout is configured or when the timeout is too short (`< 200 ms`).
pub fn effective_hang_lead_ms(timeout_ms: Option<u64>, requested_lead_ms: u64) -> Option<Duration> {
    let timeout = timeout_ms?;
    if timeout < 200 || requested_lead_ms == 0 {
        return None;
    }
    let half = timeout / 2;
    let max_lead = half.saturating_sub(1);
    if max_lead == 0 {
        return None;
    }
    Some(Duration::from_millis(requested_lead_ms.min(max_lead)))
}

#[cfg(test)]
#[path = "hang_tests.rs"]
mod tests;

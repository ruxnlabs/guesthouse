//! One run's capture, from the command's start to its result, in a thread of its own.

use super::ask::{Ask, AskedModule, MAX_ADDRS, MAX_MODULES, MAX_SEEN, Told};
use super::clock::{ClockBracket, guest_now_ns, unix_ms};
use super::crash::{crash_report, is_windows_crash_exit_code, program_of};
use super::dump_setting::{self, DumpLease};
use super::etw::{self, EtwLease};
use super::etw_kosm::{
    KosmAdapterAccumulator, KosmInfoPoller, KosmRegionsReport, count_without_stack, new_kosm_info_poller,
    replay_kosm_region_events_named,
};
use super::etw_parse::apply_kernel_startup_status;
use super::hang::{CapturedThread, Snapshots, StallDetector, Trigger, effective_hang_lead_ms};
use super::helper::ask;
use super::names::Names;
use super::processes::of_the_command;
use super::report::{Graphics, Missing, VM_LABEL, finalize_capture, make_run_id};
use super::run::{Ears, NOT_STARTED, START_FOR, Word};
use super::symbols::{module_basename, usable_pdb_paths};
use crate::exec::token::User;
use guesthouse_guest_exec::{ExecError, ExecResultPayload, LensOpen};
use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::{Duration, Instant};

/// How long the worker has to say what the threads do.
const STACKS_FOR: Duration = Duration::from_secs(3);
/// How long before that the worker holds no more threads, so that none is held when it is ended.
const RELEASED_FOR: Duration = Duration::from_secs(1);
/// What is left of the time for the data when the worker has to be done, for the rest of the work.
const REPORT_FOR: Duration = Duration::from_millis(700);
/// How long to wait for a word when there is nothing to do by itself.
const IDLE: Duration = Duration::from_secs(60);

const STARTED_LATE: &str = "the capture took long to start, so the command's start may be missing";
const STACKS_LATE: &str = "the threads' stacks were not ready in time, so they were left out";
const PATHS_LEFT_OUT: &str = "a PDB path that is none on a local drive was left out";
const NOT_ALL_WATCHED: &str = "the command had more processes than graphics' events can be captured of";
const NO_PDB_FOLDER: &str = "no PDB path is a folder on a local drive that the user can read";

/// Synchronously removes leftover volatile `LocalDumps` settings and stops leftover ETW sessions
/// left by a forcefully ended prior agent. Caller must hold the single-instance agent guard for
/// the entire call so no cleanup can run after guard release.
pub fn stop_leftovers() {
    dump_setting::clear_leftover();
    etw::stop_leftovers();
}

/// Synchronous last-resort cleanup when detached captures did not finish draining before agent
/// shutdown: attempts bounded removal of this agent's own volatile `LocalDumps` keys/marker
/// (within `dump_wait`) and unconditionally stops both ETW sessions before the single-instance
/// guard is released, bounding ETW lock acquisition and consumer thread joins to `etw_join_budget`.
pub fn force_cleanup_on_shutdown(dump_wait: Duration, etw_join_budget: Duration) {
    dump_setting::clear_own_on_shutdown_within(dump_wait);
    etw::force_stop_sessions_sync(etw_join_budget);
}

/// The capture of this command, which the user's worker runs.
pub fn capture(
    open: LensOpen,
    command: String,
    user: Arc<User>,
    worker: u32,
    timeout_ms: Option<u64>,
) -> impl FnOnce(&Ears) + Send + 'static {
    move |ears| {
        let asked = Instant::now();
        let mut session = LensSession::start(&open, &command, user, worker, timeout_ms);
        if asked.elapsed() > START_FOR {
            session.is_blind = true;
            session.note(STARTED_LATE);
        }
        ears.is_ready();
        loop {
            let hang_at = session.hang_at();
            let now = Instant::now();
            let wait = hang_at.map_or(IDLE, |at| at.saturating_duration_since(now));
            match ears.words.recv_timeout(wait) {
                Ok(Word::Starts { time_up }) => session.time_up = time_up,
                Ok(Word::New { pid, born }) => session.on_new_pid(pid, born),
                Ok(Word::Left { pid, at }) => {
                    if let Some(etw) = &mut session.etw {
                        etw.note_exit(pid, at);
                    }
                }
                Ok(Word::Seen { pids, cpu_100ns }) => session.see(pids, cpu_100ns, ears),
                Ok(Word::Stacks { trigger, threads }) => session.take_stacks(trigger, threads),
                Ok(Word::Over { exit_code, error, until }) => {
                    return ears.say(session.finish(exit_code, error, until, ears));
                }
                Err(RecvTimeoutError::Timeout) if hang_at.is_some() => session.time_is_nearly_up(ears),
                Err(RecvTimeoutError::Timeout) => {}
                Ok(Word::Dropped) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

struct LensSession {
    run_id: String,
    user: Arc<User>,
    /// The number of the command's worker, which is no process of the command's.
    worker: u32,
    since_ms: u64,
    slow_frame_ms: f64,
    track_vram: bool,
    hang_lead: Option<Duration>,
    time_up: Option<Instant>,
    pdb_paths: Vec<String>,
    /// Every process of the command that was seen, or the last of them if there were very many, and those that were there last.
    seen: Vec<u32>,
    alive: Vec<u32>,
    clock: ClockBracket,
    etw: Option<EtwLease>,
    kosm_poller: KosmInfoPoller,
    kosm_adapter: KosmAdapterAccumulator,
    /// Without it there may be no dump of a crash, for this reason.
    dumps: Result<DumpLease, String>,
    stall: StallDetector,
    snapshots: Snapshots,
    notes: Vec<String>,
    /// Nothing or not all of the run was captured.
    is_blind: bool,
}

impl LensSession {
    fn start(open: &LensOpen, command: &str, user: Arc<User>, worker: u32, timeout_ms: Option<u64>) -> Self {
        // First of all, as the host takes this for the moment it sent the command.
        let clock = ClockBracket::start();
        let (run_id, track_vram) = (make_run_id(), open.effective_track_vram());
        // Before all that takes time, as the command may not wait for it.
        let since_ms = unix_ms();
        let (pdb_paths, are_all_good) = usable_pdb_paths(&open.pdb_paths);
        let mut dumps =
            DumpLease::take().map_err(|why| format!("Windows can't be told to write crash dumps: {why}"));
        if let (Ok(dumps), Some(program)) = (&mut dumps, program_of(command)) {
            dumps.watch(&program);
        }
        let etw = EtwLease::acquire(
            &run_id,
            clock.start_qpc(),
            open.effective_slow_frame_ms(),
            track_vram,
            open.is_deep(),
            &[],
        );
        let why_blind = etw.as_ref().err().map(|why| format!("Windows' events can't be captured: {why}"));
        let mut notes: Vec<String> = why_blind.into_iter().collect();
        let mut is_blind = !notes.is_empty();
        if let Ok(lease) = &etw {
            apply_kernel_startup_status(
                lease.cpu_profiling(),
                lease.stack_tracing_note(),
                &mut notes,
                &mut is_blind,
            );
        }
        if !are_all_good {
            notes.push(PATHS_LEFT_OUT.to_owned());
        }
        Self {
            user,
            worker,
            since_ms,
            slow_frame_ms: open.effective_slow_frame_ms(),
            track_vram,
            hang_lead: effective_hang_lead_ms(timeout_ms, open.effective_hang_lead_ms()),
            time_up: None,
            pdb_paths,
            clock,
            etw: etw.ok(),
            kosm_poller: new_kosm_info_poller(),
            kosm_adapter: KosmAdapterAccumulator::default(),
            dumps,
            run_id,
            seen: Vec::new(),
            alive: Vec::new(),
            stall: StallDetector::default(),
            snapshots: Snapshots::default(),
            notes,
            is_blind,
        }
    }

    /// When the threads' stacks are to be taken, which is before the worker ends the command.
    fn hang_at(&self) -> Option<Instant> {
        self.time_up?.checked_sub(self.hang_lead?)
    }

    fn time_is_nearly_up(&mut self, ears: &Ears) {
        // Only once, whether it works or not.
        self.hang_lead = None;
        self.ask_for_stacks(Trigger::PreTimeout, ears);
    }

    /// Takes in which processes there are, and takes their threads' stacks if they have done nothing for a
    /// while.
    fn see(&mut self, pids: Vec<u32>, cpu_100ns: u64, ears: &Ears) {
        let alive = of_the_command(pids, self.worker);
        self.alive = alive.iter().map(|&(pid, _)| pid).collect();
        self.meet(alive);
        if let Some(etw) = &mut self.etw {
            etw.update_pids(&self.alive);
        }
        if self.track_vram
            && let Some(sample) = self.kosm_poller.poll()
        {
            self.kosm_adapter.record(sample);
        }
        if self.stall.observe(Instant::now(), cpu_100ns, !self.alive.is_empty()) {
            self.ask_for_stacks(Trigger::Stall, ears);
        }
    }

    fn on_new_pid(&mut self, pid: u32, born: u64) {
        let arrived = of_the_command(vec![pid], self.worker);
        if let Some(etw) = &mut self.etw
            && let Some(&(new_pid, _)) = arrived.first()
        {
            etw.note_new_pid(new_pid, born);
        }
        self.meet(arrived);
    }

    /// Takes these processes of the command in, and has Windows write a dump of their programs should they crash.
    fn meet(&mut self, processes: Vec<(u32, Option<String>)>) {
        for (pid, image) in processes {
            if !self.seen.contains(&pid) {
                if self.seen.len() >= MAX_SEEN {
                    self.seen.remove(0);
                }
                self.seen.push(pid);
            }
            // Also for a number that was there before, as Windows gives it to another program later.
            if let (Ok(dumps), Some(image)) = (&mut self.dumps, image) {
                dumps.watch(&module_basename(&image));
            }
        }
    }

    /// Has a worker look at the threads. A thread of its own waits for that, so that the capture goes on, and
    /// a later question doesn't wait for this one.
    fn ask_for_stacks(&mut self, trigger: Trigger, ears: &Ears) {
        let hold_for = (STACKS_FOR - RELEASED_FOR).as_millis() as u64;
        let question = Ask::Threads {
            pids: self.alive.clone(),
            hold_until_ms: unix_ms().saturating_add(hold_for),
            pdb_paths: self.pdb_paths.clone(),
        };
        // Set together with the time above, as starting a thread takes some too.
        let until = Instant::now() + STACKS_FOR;
        let (user, own) = (self.user.clone(), ears.own.clone());
        let look = move || {
            let threads = match ask(&user, &question, until) {
                Ok(Told::Threads(threads)) => Ok(threads),
                Ok(_) => Ok(Vec::new()),
                Err(why) => Err(why),
            };
            // The capture may be over by now.
            let _ = own.send(Word::Stacks { trigger, threads });
        };
        match thread::Builder::new().name("lens stacks".to_owned()).spawn(look) {
            Ok(_) => self.snapshots.asked(),
            Err(_) => self.note(NOT_STARTED),
        }
    }

    fn take_stacks(&mut self, trigger: Trigger, threads: Result<Vec<CapturedThread>, &'static str>) {
        let threads = threads.map_err(|why| self.note(why)).unwrap_or_default();
        self.snapshots.came(trigger, &threads, guest_now_ns());
    }

    /// Waits for the snapshots that a command which ended like this has a use for.
    fn wait_for_stacks(&mut self, error: Option<ExecError>, until: Instant, ears: &Ears) {
        while self.snapshots.is_waited_for(error) {
            let left = until.saturating_duration_since(Instant::now());
            match ears.words.recv_timeout(left) {
                Ok(Word::Stacks { trigger, threads }) => self.take_stacks(trigger, threads),
                Ok(Word::Dropped) => return,
                Ok(_) => {}
                Err(_) => return self.note(STACKS_LATE),
            }
        }
    }

    /// Has the worker answer, and notes it if there is no answer.
    fn ask(&mut self, question: &Ask, until: Instant) -> Option<Told> {
        ask(&self.user, question, until).map_err(|why| self.note(why)).ok()
    }

    fn note(&mut self, why: &str) {
        if !self.notes.iter().any(|note| note == why) {
            self.notes.push(why.to_owned());
        }
    }

    /// Ends the capture. The worker is only asked for what it can say in time, so that what is there without
    /// it still gets into the result.
    fn finish(
        mut self,
        exit_code: Option<i64>,
        error: Option<ExecError>,
        until: Instant,
        ears: &Ears,
    ) -> Box<ExecResultPayload> {
        let worker_until = until.checked_sub(REPORT_FOR).unwrap_or(until);
        let (clock_sync, counter_error_ns) = self.clock.finish();
        if self.track_vram
            && self.kosm_adapter.samples() == 0
            && let Some(sample) = self.kosm_poller.poll()
        {
            self.kosm_adapter.record(sample);
        }
        let mut raw = self.etw.take().map(EtwLease::finish).unwrap_or_default();
        let crash = exit_code.filter(|&code| is_windows_crash_exit_code(code)).map(|code| {
            let (pids, pdb_paths) = (self.seen.clone(), self.pdb_paths.clone());
            // The other half of the time is for the names.
            let dump_until = Instant::now() + worker_until.saturating_duration_since(Instant::now()) / 2;
            let told = self.ask(&Ask::Dump { pids, since_ms: self.since_ms, pdb_paths }, dump_until);
            let dump = told.and_then(|told| if let Told::Dump(dump) = told { dump } else { None });
            if dump.is_none()
                && let Err(why) = &self.dumps
            {
                self.note(&why.clone());
            }
            crash_report(code, dump, guest_now_ns())
        });
        let addrs = raw.addrs(MAX_ADDRS);
        let mut names = Names::of(raw.module_map());
        if !self.pdb_paths.is_empty() && !addrs.is_empty() {
            let ranges = names.modules().ranges_of(&addrs);
            let asked = ranges.into_iter().take(MAX_MODULES).map(|range| AskedModule {
                base: range.base,
                size: range.size,
                path: range.image_path.clone(),
            });
            let (modules, pdb_paths) = (asked.collect(), self.pdb_paths.clone());
            let question = Ask::Names { addrs: addrs.clone(), modules, pdb_paths };
            match self.ask(&question, worker_until) {
                Some(Told::Names(told)) => names.add(&addrs, told),
                Some(Told::NoFolder) => self.note(NO_PDB_FOLDER),
                _ => {}
            }
        }
        self.wait_for_stacks(error, worker_until, ears);
        let hang = std::mem::take(&mut self.snapshots).of_the_end(error);
        if raw.has_unwatched {
            self.note(NOT_ALL_WATCHED);
        }
        if raw.etw_blind {
            self.is_blind = true;
        }
        for err in &raw.etw_errors {
            self.note(err);
        }
        let drops = raw.drops;
        let faults = std::mem::take(&mut raw.faults);
        let ways = std::mem::take(&mut raw.ways).rows(&raw.folder);
        let kosm_events = std::mem::take(&mut raw.kosm_region_events);
        let kosm_regions = self.track_vram.then(|| KosmRegionsReport {
            allocs_without_stack: count_without_stack(&kosm_events),
            process: replay_kosm_region_events_named(kosm_events, &names, &clock_sync),
            adapter: self.kosm_adapter.summary(),
        });
        let drain_timing = raw.drain_timing.take();
        let (frames, vram) = raw.reports(&names, &clock_sync, self.track_vram);
        let notes: Vec<&str> = self.notes.iter().map(String::as_str).collect();
        let mut data = Box::new(ExecResultPayload { exit_code, error, ..Default::default() });
        finalize_capture(
            &self.run_id,
            VM_LABEL,
            self.slow_frame_ms,
            clock_sync,
            &frames,
            vram.as_ref(),
            Graphics {
                faults,
                ways,
                kosm_regions: kosm_regions.as_ref(),
                counter_error_ns,
                drain_timing: drain_timing.as_deref(),
            },
            hang.as_ref(),
            crash.as_ref(),
            drops,
            Missing { notes: &notes, is_blind: self.is_blind },
            &mut data,
        );
        data
    }
}

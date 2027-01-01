//! Per-command Linux Lens capture session coordinating `KOSM_LENS_DIR`, `ClockBracket`,
//! periodic feed polling, cgroup PID/CPU tracking, and pre-kill `/proc` hang sampling.

use crate::account::Account;
use crate::cgroup::Group;
use crate::child::Environment;
use crate::lens::clock::ClockBracket;
use crate::lens::dir::LensDir;
use crate::lens::feed::{self, FeedCollector};
use crate::lens::report::{
    HangSample, ProcSample, ReportInput, command_basename, depth_str, finalize_linux_result,
};
use guesthouse_guest_exec::lens::LensDepth;
use guesthouse_guest_exec::{ClockSync, ExecOpen, ExecResultPayload, LensOpen, LensResult};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const POLL_INTERVAL: Duration = Duration::from_millis(150);
const MAX_OBSERVED_PIDS: usize = 64;
const MAX_HANG_SAMPLE_PIDS: usize = 32;
const MAX_PROC_FILE_BYTES: u64 = 4096;

static NEXT_RUN_SEQ: AtomicU64 = AtomicU64::new(1);
static NEXT_EVENT_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_run_id() -> String {
    let seq = NEXT_RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("r-{}-{seq}", std::process::id())
}

fn make_event_id() -> String {
    let seq = NEXT_EVENT_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("g{}-{seq}", std::process::id())
}

/// Active Linux Lens capture state owned by one running command.
pub struct LinuxLensSession {
    run_id: String,
    depth: LensDepth,
    slow_frame_ms: f64,
    main_proc: Option<String>,
    dir: Option<LensDir>,
    clock: ClockBracket,
    clock_sync: Option<ClockSync>,
    feed: FeedCollector,
    scratch: Vec<u8>,
    observed_pids: BTreeSet<u32>,
    proc_names: BTreeMap<u32, String>,
    cpu_usage_last_usec: Option<u64>,
    capture_failed: bool,
    env_conflict: bool,
    extra_notes: Vec<String>,
    next_poll: Instant,
}

impl LinuxLensSession {
    /// Creates `KOSM_LENS_DIR`, populates `KOSM_LENS_DIR` and `KOSM_LENS_DEPTH` in `session_env`
    /// (unless `open.env` overrides `KOSM_LENS_DIR`), and adopts the pre-started [`ClockBracket`].
    pub fn start(
        stream_id: u32,
        open: &ExecOpen,
        lens_open: &LensOpen,
        account: &Account,
        session_env: &mut Environment,
        clock: ClockBracket,
    ) -> Self {
        let depth = if lens_open.is_deep() { LensDepth::Deep } else { LensDepth::Light };
        let slow_frame_ms = lens_open.effective_slow_frame_ms();
        let xdg = effective_env_value(open, session_env, OsStr::new("XDG_RUNTIME_DIR"));
        let env_conflict = open.env.iter().any(|(name, _)| name == "KOSM_LENS_DIR");
        let mut capture_failed = false;
        let mut extra_notes = Vec::new();
        let dir = if env_conflict {
            extra_notes.push(
                "Command environment overrides KOSM_LENS_DIR; guest present feed capture is unavailable."
                    .to_owned(),
            );
            None
        } else {
            match LensDir::create(stream_id, account.uid(), account.gid(), xdg.as_deref()) {
                Ok(dir) => {
                    session_env.insert(OsString::from("KOSM_LENS_DIR"), dir.path().as_os_str().to_owned());
                    session_env.insert(OsString::from("KOSM_LENS_DEPTH"), OsString::from(depth_str(depth)));
                    Some(dir)
                }
                Err(err) => {
                    capture_failed = true;
                    extra_notes.push(format!("Could not create KOSM_LENS_DIR: {:?}", err.kind()));
                    None
                }
            }
        };
        Self {
            run_id: make_run_id(),
            depth,
            slow_frame_ms,
            main_proc: command_basename(&open.command),
            dir,
            clock,
            clock_sync: None,
            feed: FeedCollector::default(),
            scratch: Vec::new(),
            observed_pids: BTreeSet::new(),
            proc_names: BTreeMap::new(),
            cpu_usage_last_usec: None,
            capture_failed,
            env_conflict,
            extra_notes,
            // Poll immediately once the child PID is known so short-lived commands capture comm/state.
            next_poll: Instant::now(),
        }
    }

    pub fn next_poll(&self) -> Instant {
        self.next_poll
    }

    pub fn poll_if_due(&mut self, group: &Group, main_pid: Option<u32>) {
        if Instant::now() >= self.next_poll {
            self.poll(group, main_pid);
        }
    }

    pub fn poll(&mut self, group: &Group, main_pid: Option<u32>) {
        self.next_poll = Instant::now() + POLL_INTERVAL;
        self.record_pids(group, main_pid);
        if let Some(usage) = group.cpu_usage_usec() {
            self.cpu_usage_last_usec = Some(usage);
        }
        if let Some(dir) = &self.dir {
            feed::poll_dir(&mut self.feed, dir.fd(), &mut self.scratch);
        }
    }

    /// Samples live cgroup PIDs' `/proc/<pid>/comm`, `/proc/<pid>/stat` state, and `/proc/<pid>/wchan`
    /// right before `cgroup.kill` terminates a timed-out command tree.
    pub fn sample_hang(&mut self, group: &Group, main_pid: Option<u32>) -> HangSample {
        let mut live = group.pids();
        if let Some(pid) = main_pid
            && pid != 0
            && !live.contains(&pid)
        {
            live.insert(0, pid);
        }
        if let Some(usage) = group.cpu_usage_usec() {
            self.cpu_usage_last_usec = Some(usage);
        }
        let mut procs = Vec::new();
        for pid in live.into_iter().take(MAX_HANG_SAMPLE_PIDS) {
            self.note_pid(pid);
            let comm = read_proc_file(pid, "comm");
            if let Some(ref name) = comm {
                self.proc_names.insert(pid, name.clone());
            }
            let proc_name = comm
                .or_else(|| self.proc_names.get(&pid).cloned())
                .or_else(|| if Some(pid) == main_pid { self.main_proc.clone() } else { None });
            let state = read_proc_file(pid, "stat").and_then(|text| parse_proc_stat_state(&text));
            let wchan = read_proc_file(pid, "wchan");
            procs.push(ProcSample { pid, proc_name, state, wchan });
        }
        HangSample { procs, cpu_usage_usec: self.cpu_usage_last_usec }
    }

    /// Records the end [`ClockSync`] boundary without draining or deleting `KOSM_LENS_DIR`.
    pub fn stop_clock(&mut self) {
        if self.clock_sync.is_none() {
            self.clock_sync = Some(self.clock.finish());
        }
    }

    /// Runs a final feed/cgroup drain after writers have stopped.
    pub fn final_drain(&mut self, group: &Group, main_pid: Option<u32>) {
        self.poll(group, main_pid);
    }

    /// Deletes `KOSM_LENS_DIR` once no writers remain.
    pub fn cleanup(&mut self) {
        if let Some(dir) = self.dir.take() {
            dir.cleanup();
        }
    }

    pub fn build_result(
        mut self,
        result: &ExecResultPayload,
        signal: Option<i32>,
        main_pid: Option<u32>,
        hang_sample: Option<&HangSample>,
    ) -> LensResult {
        self.stop_clock();
        self.cleanup();
        let clock_sync = self.clock_sync.take().unwrap_or_else(|| self.clock.finish());
        let observed_pids: Vec<u32> = self.observed_pids.iter().copied().collect();
        let input = ReportInput {
            run_id: &self.run_id,
            depth: self.depth,
            slow_frame_ms: self.slow_frame_ms,
            clock_sync,
            feed: &self.feed,
            observed_pids: &observed_pids,
            proc_names: &self.proc_names,
            main_pid,
            main_proc: self.main_proc.as_deref(),
            exit_code: result.exit_code,
            signal,
            error: result.error,
            hang_sample,
            capture_failed: self.capture_failed,
            env_conflict: self.env_conflict,
            extra_notes: &self.extra_notes,
        };
        finalize_linux_result(input, &mut make_event_id)
    }

    fn record_pids(&mut self, group: &Group, main_pid: Option<u32>) {
        if let Some(pid) = main_pid {
            self.note_pid_with_comm(pid);
        }
        for pid in group.pids() {
            self.note_pid_with_comm(pid);
        }
    }

    fn note_pid(&mut self, pid: u32) {
        if pid != 0 && (self.observed_pids.len() < MAX_OBSERVED_PIDS || self.observed_pids.contains(&pid)) {
            self.observed_pids.insert(pid);
        }
    }

    fn note_pid_with_comm(&mut self, pid: u32) {
        if pid == 0 {
            return;
        }
        self.note_pid(pid);
        if (self.proc_names.len() < MAX_OBSERVED_PIDS || self.proc_names.contains_key(&pid))
            && let Some(comm) = read_proc_file(pid, "comm")
        {
            self.proc_names.insert(pid, comm);
        }
    }
}

fn effective_env_value(open: &ExecOpen, session_env: &Environment, key: &OsStr) -> Option<OsString> {
    open.env
        .iter()
        .rev()
        .find(|(name, _)| OsStr::new(name.as_str()) == key)
        .map(|(_, value)| OsString::from(value))
        .or_else(|| session_env.get(key).cloned())
}

fn read_proc_file(pid: u32, name: &str) -> Option<String> {
    let mut text = String::new();
    File::open(format!("/proc/{pid}/{name}"))
        .ok()?
        .take(MAX_PROC_FILE_BYTES)
        .read_to_string(&mut text)
        .ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Extracts the single-letter state field from `/proc/<pid>/stat` (safe when `comm` contains `)`).
fn parse_proc_stat_state(stat: &str) -> Option<String> {
    let rest = stat.rsplit_once(") ")?.1;
    let ch = rest.chars().next()?;
    ch.is_ascii_alphabetic().then(|| ch.to_string())
}

// SPDX-License-Identifier: GPL-2.0-or-later
//! On-demand host-side wake, command completion and interrupt times, on one monotonic clock.

use std::collections::{BTreeMap, VecDeque};
#[cfg(target_os = "macos")]
use std::fs::File;
#[cfg(target_os = "macos")]
use std::io::{self, BufWriter, Write};
#[cfg(target_os = "macos")]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, MutexGuard, OnceLock};
#[cfg(target_os = "macos")]
use std::thread::JoinHandle;
use std::time::Instant;
#[cfg(target_os = "macos")]
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(target_os = "macos")]
use crate::GuestMemory;

const MOST_PENDING: usize = 4096;
const MOST_LINES: usize = 1 << 16;
/// A capture asked for longer is held to this.
#[cfg(target_os = "macos")]
const MOST_SECONDS: u64 = 60;

#[derive(Default)]
pub(crate) struct Trace {
    active: AtomicBool,
    clock: OnceLock<Instant>,
    state: Mutex<State>,
    /// The thread writing the current or last capture's file, until it has flushed its last line.
    #[cfg(target_os = "macos")]
    writer: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct State {
    since: u64,
    until: u64,
    rings: BTreeMap<u32, Ring>,
    lines: VecDeque<String>,
    dropped: u64,
}

struct Ring {
    cell: u32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    read_at: Option<u64>,
    pending: VecDeque<Pending>,
}

pub(crate) struct Command {
    pub stamp: u32,
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub end: u32,
    pub kind: &'static str,
    pub length: u32,
    pub resources: u32,
    pub buffers: u32,
}

struct Pending {
    command: Command,
    arrived: u64,
    read: u64,
}

#[derive(Default)]
pub(crate) struct Wake {
    pub arrived: u64,
    pub copied: u64,
    pub judged: u64,
    pub commands: Vec<Command>,
}

fn record(lines: &mut VecDeque<String>, dropped: &mut u64, line: String) {
    if lines.len() >= MOST_LINES {
        lines.pop_front();
        *dropped += 1;
    }
    lines.push_back(line);
}

impl State {
    fn covers(&self, at: u64) -> bool {
        self.since <= at && at < self.until
    }

    #[cfg(target_os = "macos")]
    fn line(&mut self, line: String) {
        record(&mut self.lines, &mut self.dropped, line);
    }
}

impl Trace {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn now(&self) -> u64 {
        self.clock.get_or_init(Instant::now).elapsed().as_nanos() as u64
    }

    pub fn active(&self) -> bool {
        self.active.load(Relaxed)
    }

    /// Publish the commands before telling the framework, which may stamp them inside its call.
    pub fn passed(&self, ring: u32, cell: u32, read_at: Option<u64>, wake: &mut Wake) {
        let mut state = self.lock();
        if !state.covers(wake.arrived) || !state.covers(wake.judged) || wake.commands.is_empty() {
            return;
        }
        let entry =
            state.rings.entry(ring).or_insert_with(|| Ring { cell, read_at, pending: VecDeque::new() });
        let mut dropped = 0;
        for command in wake.commands.drain(..) {
            if entry.pending.len() >= MOST_PENDING {
                entry.pending.pop_front();
                dropped += 1;
            }
            entry.pending.push_back(Pending { command, arrived: wake.arrived, read: 0 });
        }
        state.dropped += dropped;
    }

    pub fn stamped(&self, cell: u32, stamp: u32) {
        let now = self.now();
        let mut state = self.lock();
        if !state.covers(now) {
            return;
        }
        // Stamps are cumulative for their ring and wrap at 2^32.
        let State { rings, lines, dropped, .. } = &mut *state;
        let Some((&ring, entry)) = rings.iter_mut().find(|(_, entry)| entry.cell == cell) else { return };
        while entry.pending.front().is_some_and(|p| stamp.wrapping_sub(p.command.stamp) as i32 >= 0) {
            let Some(Pending { command, arrived, read }) = entry.pending.pop_front() else { break };
            let Command { stamp, kind, length, resources, buffers, .. } = command;
            record(
                lines,
                dropped,
                format!("c {ring} {stamp} {kind} {length} {resources} {buffers} {arrived} {read} {now}"),
            );
        }
    }

    pub fn forget_ring(&self, ring: u32) {
        if self.active() {
            self.lock().rings.remove(&ring);
        }
    }

    pub fn forget_cell(&self, cell: u32) {
        if self.active() {
            self.lock().rings.retain(|_, ring| ring.cell != cell);
        }
    }

    pub fn forget_rings(&self) {
        if self.active() {
            self.lock().rings.clear();
        }
    }
    pub fn wake(&self) -> Option<Wake> {
        self.active().then(|| Wake { arrived: self.now(), ..Wake::default() })
    }
}

#[cfg(target_os = "macos")]
impl Trace {
    pub fn returned(&self, ring: u32, wake: Wake, called: u64) {
        let now = self.now();
        let mut state = self.lock();
        if state.covers(wake.arrived) && state.covers(now) {
            let Wake { arrived, copied, judged, .. } = wake;
            state.line(format!("w {ring} {arrived} {copied} {judged} {called} {now}"));
        }
    }

    pub fn interrupt_told(&self, begun: u64) {
        let now = self.now();
        let mut state = self.lock();
        if state.covers(begun) && state.covers(now) {
            state.line(format!("i {begun} {now}"));
        }
    }

    fn header(&self, state: &State) -> String {
        let now = self.now();
        let until = if state.covers(now) { state.until } else { 0 };
        let unix = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_nanos());
        format!("pvg-host trace 1 now_ns {now} until_ns {until} unix_ns {unix} dropped {}", state.dropped)
    }

    pub fn status(&self) -> String {
        self.header(&self.lock())
    }

    fn writer(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// A capture is being taken. For one that has ended, this waits the few milliseconds its
    /// writer may still take to flush the last lines, so a new capture can take the file.
    pub fn running(&self) -> bool {
        let mut writer = self.writer();
        if self.active() {
            return true;
        }
        if let Some(writer) = writer.take() {
            let _ = writer.join();
        }
        false
    }

    /// Ends the capture and waits for its writer to flush the last lines, which takes a few
    /// milliseconds.
    pub fn stop(&self) {
        {
            let mut state = self.lock();
            state.until = 0;
            self.active.store(false, Relaxed);
        }
        if let Some(writer) = self.writer().take() {
            let _ = writer.join();
        }
    }

    /// Starts a capture of `seconds`, at most a minute, unless one is running. The answer is the
    /// file's first line and the seconds taken.
    pub fn arm(self: &Arc<Self>, seconds: u64, mut file: File, memory: GuestMemory) -> io::Result<String> {
        if self.running() {
            return Err(io::Error::other("a trace is running"));
        }
        let mut writer = self.writer();
        let mut state = self.lock();
        let since = self.now();
        let seconds = seconds.clamp(1, MOST_SECONDS);
        let until = since + seconds * 1_000_000_000;
        let next = State { since, until, ..State::default() };
        let head = self.header(&next);
        writeln!(file, "{head}")?;
        let trace = Arc::clone(self);
        *writer = Some(std::thread::Builder::new().name("pvg-trace".to_owned()).spawn(move || {
            if let Err(error) = trace.write(since, file, &memory) {
                let mut state = trace.lock();
                if state.since == since {
                    state.until = 0;
                    state.rings.clear();
                    state.lines.clear();
                    trace.active.store(false, Relaxed);
                }
                eprintln!("pvg-host: writing trace.txt: {error}");
            }
        })?);
        *state = next;
        self.active.store(true, Relaxed);
        Ok(format!("{head} seconds {seconds}"))
    }

    fn write(&self, since: u64, file: File, memory: &GuestMemory) -> io::Result<()> {
        let mut file = BufWriter::new(file);
        let mut written = Instant::now();
        loop {
            let (busy, done, batch) = {
                let mut state = self.lock();
                if state.since != since {
                    return Ok(());
                }
                let now = self.now();
                let done = !state.covers(now);
                let mut busy = false;
                if done {
                    state.until = 0;
                    state.rings.clear();
                    self.active.store(false, Relaxed);
                } else {
                    for ring in state.rings.values_mut().filter(|ring| !ring.pending.is_empty()) {
                        if let Some(read) = ring.read_at.and_then(|at| memory.word(at)) {
                            ring.mark_read(read, now);
                            busy |= ring.pending.back().is_some_and(|p| p.read == 0);
                        }
                    }
                }
                let batch = (done || written.elapsed() >= Duration::from_secs(1))
                    .then(|| (std::mem::take(&mut state.lines), self.header(&state)));
                (busy, done, batch)
            };
            if let Some((lines, head)) = batch {
                for line in lines {
                    writeln!(file, "{line}")?;
                }
                // A trailing header gives readers the current drop count, including at the end.
                writeln!(file, "{head}")?;
                file.flush()?;
                written = Instant::now();
            }
            if done {
                return Ok(());
            }
            std::thread::sleep(if busy { Duration::from_micros(100) } else { Duration::from_millis(2) });
        }
    }
}

#[cfg(target_os = "macos")]
impl Ring {
    fn mark_read(&mut self, read: u32, now: u64) {
        for pending in self.pending.iter_mut().filter(|p| p.read == 0) {
            if (read.wrapping_sub(pending.command.end) as i32) < 0 {
                break;
            }
            pending.read = now;
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn a_captured_wake_matches_its_commands_across_ring_and_stamp_wrap() {
        let trace = Trace::default();
        trace.lock().until = u64::MAX;
        let mut wake = Wake { arrived: trace.now(), copied: trace.now(), ..Wake::default() };
        wake.commands = [(u32::MAX, u32::MAX - 3), (0, 8)]
            .map(|(stamp, end)| Command { stamp, end, kind: "exec", length: 12, resources: 7, buffers: 2 })
            .into();
        wake.judged = trace.now();
        trace.passed(2, 8, Some(0), &mut wake);
        let arrived = wake.arrived;
        let called = trace.now();
        trace.returned(2, wake, called);
        let read = trace.now();
        trace.lock().rings.get_mut(&2).unwrap().mark_read(0, read);
        trace.stamped(8, 0);
        trace.interrupt_told(trace.now());

        let state = trace.lock();
        assert_eq!(state.lines.len(), 4);
        assert!(state.lines[0].starts_with(&format!("w 2 {arrived} ")));
        assert!(state.lines[1].starts_with(&format!("c 2 {} exec 12 7 2 {arrived} {read} ", u32::MAX)));
        assert!(state.lines[2].starts_with(&format!("c 2 0 exec 12 7 2 {arrived} 0 ")));
        assert!(state.lines[3].starts_with("i "));
    }
}

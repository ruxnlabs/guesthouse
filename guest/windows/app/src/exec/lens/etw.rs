//! The capture of Windows' events, which all runs with Lens share: the two sessions start with the first run and
//! stop with the last, and each run holds a lease on them.
//!
//! What the events say is worked out in [`correlate`](super::correlate), and no file is opened here.

use super::ask::MAX_MODULES;
use super::correlate::{RawCapture, RawModule};
use super::etw_events::{MAX_TID_MAP, Subscriber, Subscribers, spawn_consumer};
use super::etw_session::{
    GPU_SESSION_NAME, KERNEL_SESSION_NAME, MAX_PIDS_FILTER, lost_by, refresh_gpu_pid_filter,
    start_gpu_session, start_kernel_session, stop_leftover, stop_session,
};
use super::gpu_pids::{choose, update_alive};
use super::processes::{each_thread, image_path_of, modules_of};
use super::symbols::normalize_local_pe_path;
use crate::exec::control::lock;
use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use windows_sys::Win32::System::Diagnostics::Etw::{CONTROLTRACE_HANDLE, CloseTrace, PROCESSTRACE_HANDLE};

struct SharedHub {
    kernel_handle: CONTROLTRACE_HANDLE,
    gpu_handle: CONTROLTRACE_HANDLE,
    kernel_consumer: PROCESSTRACE_HANDLE,
    gpu_consumer: PROCESSTRACE_HANDLE,
    threads: Vec<JoinHandle<()>>,
    subscribers: Arc<Subscribers>,
    /// The processes that graphics' events are captured of now.
    gpu_pids: Vec<u32>,
}

// SAFETY: the handles are Windows' numbers for the sessions, which any thread may use.
unsafe impl Send for SharedHub {}

// The locks are always taken in the order `SESSION_LIFECYCLE`, `HUB`, subscribers, and the thread of an event
// only ever takes the last one.
static SESSION_LIFECYCLE: Mutex<()> = Mutex::new(());
static HUB: Mutex<Option<SharedHub>> = Mutex::new(None);

/// Stops what an agent left running that was ended by force, as Windows goes on with it for ever. Only the one
/// agent that serves may call this. A thread does it, so that nothing waits for Windows but a capture.
pub fn stop_leftovers() {
    let stop = || {
        let _lifecycle = lock(&SESSION_LIFECYCLE);
        // Those of this agent's own took the place of any others.
        if lock(&HUB).is_none() {
            [KERNEL_SESSION_NAME, GPU_SESSION_NAME].into_iter().for_each(stop_leftover);
        }
    };
    // Without it, the next capture still replaces them.
    let _ = thread::Builder::new().name("lens leftovers".to_owned()).spawn(stop);
}

/// One run's part of the capture.
pub struct EtwLease {
    run_id: String,
    subscribers: Arc<Subscribers>,
    /// What the sessions had lost before this run.
    lost_before: (u32, u32),
    is_over: bool,
}

impl EtwLease {
    pub fn acquire(run_id: &str, track_vram: bool, pids: &[u32]) -> io::Result<Self> {
        let _lifecycle = lock(&SESSION_LIFECYCLE);
        let mut hub = lock(&HUB);
        let hub = match &mut *hub {
            Some(hub) => hub,
            none => none.insert(start_hub()?),
        };
        let lost_before = hub.lost();
        let mut run = Subscriber { track_vram, ..Subscriber::default() };
        run.raw.pids = pids.iter().copied().collect();
        update_alive(&mut run.alive, pids);
        if !pids.is_empty() {
            seed_threads(&mut run.tid_to_pid, &run.raw.pids);
            Looked::at(pids).add_to(&mut run);
        }
        let subscribers = Arc::clone(&hub.subscribers);
        lock(&subscribers).insert(run_id.to_owned(), run);
        hub.watch_gpu();
        Ok(Self { run_id: run_id.to_owned(), subscribers, lost_before, is_over: false })
    }

    /// Takes in the processes the command has now.
    pub fn update_pids(&mut self, pids: &[u32]) {
        let (mut new, mut unknown) = (HashSet::new(), Vec::new());
        if let Some(run) = lock(&self.subscribers).get_mut(&self.run_id) {
            update_alive(&mut run.alive, pids);
            new.extend(pids.iter().copied().filter(|&pid| run.raw.pids.insert(pid)));
            unknown.extend(pids.iter().copied().filter(|pid| !run.has_modules_of.contains(pid)));
            if !new.is_empty() {
                seed_threads(&mut run.tid_to_pid, &new);
            }
        }
        if !unknown.is_empty() {
            // Windows takes a while for this, so no event has to wait for it.
            let looked = Looked::at(&unknown);
            if let Some(run) = lock(&self.subscribers).get_mut(&self.run_id) {
                looked.add_to(run);
            }
        }
        if let Some(hub) = &mut *lock(&HUB) {
            hub.watch_gpu();
        }
    }

    /// Ends this run's part, and gives all that was kept of it.
    pub fn finish(mut self) -> RawCapture {
        let (raw, (events, buffers)) = self.end();
        let mut raw = raw.unwrap_or_default();
        raw.drops.etw_events_lost = events.saturating_sub(self.lost_before.0);
        raw.drops.etw_buffers_lost = buffers.saturating_sub(self.lost_before.1);
        raw
    }

    fn end(&mut self) -> (Option<RawCapture>, (u32, u32)) {
        self.is_over = true;
        let _lifecycle = lock(&SESSION_LIFECYCLE);
        let is_last = lock(&self.subscribers).keys().all(|run| *run == self.run_id);
        let lost = if is_last {
            // Not with the lock held, as this waits for the last events to be taken in.
            let hub = lock(&HUB).take();
            hub.map_or((0, 0), SharedHub::stop)
        } else {
            lock(&HUB).as_ref().map_or((0, 0), SharedHub::lost)
        };
        let run = lock(&self.subscribers).remove(&self.run_id);
        // The others get the places that this run had.
        if let Some(hub) = &mut *lock(&HUB) {
            hub.watch_gpu();
        }
        (run.map(|run| run.raw), lost)
    }
}

impl Drop for EtwLease {
    fn drop(&mut self) {
        if !self.is_over {
            self.end();
        }
    }
}

impl SharedHub {
    /// Has the graphics' events captured of the processes that run now, if those are others than before.
    fn watch_gpu(&mut self) {
        let mut runs = lock(&self.subscribers);
        let alive: Vec<&[u32]> = runs.values().map(|run| &run.alive[..]).collect();
        let chosen = choose(&alive, MAX_PIDS_FILTER);
        for run in runs.values_mut() {
            run.raw.has_unwatched |= run.alive.iter().any(|pid| !chosen.contains(pid));
        }
        // Not with the lock held, as Windows may wait for the events there are.
        drop(runs);
        if chosen != self.gpu_pids && !chosen.is_empty() {
            refresh_gpu_pid_filter(self.gpu_handle, &chosen);
            self.gpu_pids = chosen;
        }
    }

    fn lost(&self) -> (u32, u32) {
        both(lost_by(KERNEL_SESSION_NAME, self.kernel_handle), lost_by(GPU_SESSION_NAME, self.gpu_handle))
    }

    fn stop(self) -> (u32, u32) {
        let lost = both(
            stop_session(KERNEL_SESSION_NAME, self.kernel_handle),
            stop_session(GPU_SESSION_NAME, self.gpu_handle),
        );
        // SAFETY: both were opened with the sessions and are closed once. That ends their threads.
        unsafe {
            CloseTrace(self.kernel_consumer);
            CloseTrace(self.gpu_consumer);
        }
        for thread in self.threads {
            let _ = thread.join();
        }
        lost
    }
}

fn both(one: (u32, u32), other: (u32, u32)) -> (u32, u32) {
    (one.0.saturating_add(other.0), one.1.saturating_add(other.1))
}

fn start_hub() -> io::Result<SharedHub> {
    let kernel_handle = start_kernel_session()?;
    let stop_kernel = || stop_session(KERNEL_SESSION_NAME, kernel_handle);
    let gpu_handle = start_gpu_session().inspect_err(|_| {
        stop_kernel();
    })?;
    let stop_both = || {
        stop_kernel();
        stop_session(GPU_SESSION_NAME, gpu_handle);
    };
    let subscribers = Arc::new(Subscribers::default());
    let (kernel_consumer, kernel_thread) =
        spawn_consumer(KERNEL_SESSION_NAME, Arc::clone(&subscribers)).inspect_err(|_| stop_both())?;
    match spawn_consumer(GPU_SESSION_NAME, Arc::clone(&subscribers)) {
        Ok((gpu_consumer, gpu_thread)) => Ok(SharedHub {
            kernel_handle,
            gpu_handle,
            kernel_consumer,
            gpu_consumer,
            threads: vec![kernel_thread, gpu_thread],
            subscribers,
            gpu_pids: Vec::new(),
        }),
        Err(error) => {
            stop_both();
            // SAFETY: it was just opened, and is closed once. That ends its thread.
            unsafe { CloseTrace(kernel_consumer) };
            let _ = kernel_thread.join();
            Err(error)
        }
    }
}

/// What Windows says of the modules of some processes.
struct Looked {
    modules: Vec<RawModule>,
    /// Those whose modules have whole paths. The others are asked about again.
    known: Vec<u32>,
    images: Vec<(u32, String)>,
}

impl Looked {
    fn at(pids: &[u32]) -> Self {
        let mut looked = Self { modules: Vec::new(), known: Vec::new(), images: Vec::new() };
        for &pid in pids {
            let modules = modules_of(pid);
            if modules.iter().any(|(_, _, path)| normalize_local_pe_path(path).is_some()) {
                looked.known.push(pid);
            } else if let Some(path) = image_path_of(pid).and_then(|path| normalize_local_pe_path(&path)) {
                looked.images.push((pid, path));
            }
            let modules = modules.into_iter().map(|(base, size, path)| RawModule { pid, base, size, path });
            looked.modules.extend(modules);
        }
        looked
    }

    fn add_to(self, run: &mut Subscriber) {
        run.has_modules_of.extend(self.known);
        for (pid, path) in self.images {
            run.raw.image_paths.entry(pid).or_insert(path);
        }
        let room = MAX_MODULES.saturating_sub(run.raw.modules.len());
        run.raw.modules.extend(self.modules.into_iter().take(room));
    }
}

/// Learns whose the threads are that were there before the capture, as Windows only says it of new ones.
fn seed_threads(tid_to_pid: &mut HashMap<u32, u32>, pids: &HashSet<u32>) {
    each_thread(|thread, process| {
        if thread != 0 && pids.contains(&process) && tid_to_pid.len() < MAX_TID_MAP {
            tid_to_pid.insert(thread, process);
        }
    });
}

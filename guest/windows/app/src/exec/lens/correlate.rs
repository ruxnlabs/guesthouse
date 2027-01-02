//! What a run's raw ETW events come to: slow frames and what took the time, and who holds video memory.

use super::etw_kosm::RawKosmRegionEvent;
use super::etw_parse::{EtwDropStats, RawVramEvent, replay_vram_events};
use super::names::{Names, StackNames};
use super::symbols::{ModuleMap, module_basename, normalize_local_pe_path};
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::{
    FoldEvent, FrameFolder, FrameProfileReport, UNKNOWN_ADDR, VramSummary, is_system_frame,
};
use std::collections::{HashMap, HashSet, VecDeque};

/// The most events of video memory that are kept of one run.
pub const MAX_RAW_SAMPLES: usize = 65_536;
/// The most different addresses that are counted, to find the most frequent ones.
const MAX_COUNTED: usize = 262_144;

#[derive(Debug, Clone)]
pub struct RawModule {
    pub pid: u32,
    pub base: u64,
    pub size: u64,
    pub path: String,
}

/// Says which address of a callstack stands for it, as soon as the stack comes: the first in the command's own
/// code, or else the innermost. The module alone tells that, so no name is needed for it.
#[derive(Debug, Default)]
struct Places {
    map: ModuleMap,
    /// How many of the run's modules are in the map.
    mapped: usize,
    is_own: HashMap<u64, bool>,
}

impl Places {
    fn place_of(&mut self, modules: &[RawModule], addrs: &[u64]) -> u64 {
        if self.mapped < modules.len() {
            for module in &modules[self.mapped..] {
                self.map.insert(module.base, module.size, &module.path);
            }
            self.mapped = modules.len();
            self.is_own.clear();
        }
        let own = addrs.iter().copied().find(|&addr| self.is_own(addr));
        own.or_else(|| addrs.first().copied()).unwrap_or(UNKNOWN_ADDR)
    }

    fn is_own(&mut self, addr: u64) -> bool {
        if let Some(&is_own) = self.is_own.get(&addr) {
            return is_own;
        }
        let is_own = self.map.range_of(addr).is_some_and(|range| !is_system_frame(&range.name));
        if self.is_own.len() < MAX_COUNTED {
            self.is_own.insert(addr, is_own);
        }
        is_own
    }
}

/// All that was kept of one run.
#[derive(Debug, Default)]
pub struct RawCapture {
    /// Only events later than both the run and this PID's creation can belong to it.
    pub started: u64,
    born: HashMap<u32, u64>,
    /// Every process of the command that was seen.
    pub pids: HashSet<u32>,
    // ETW buffers can arrive after the job has reported the end of a process.
    exited: HashMap<u32, u64>,
    // The opposite race matters too. Up to 64 valid driver records, 127 bytes each.
    early: VecDeque<(u32, u64, Vec<u8>)>,
    /// The whole paths of programs, for those that Windows' events only name.
    pub image_paths: HashMap<u32, String>,
    pub modules: Vec<RawModule>,
    /// The frames and threads, which are not kept as they came but counted right away.
    pub folder: FrameFolder,
    places: Places,
    pub vram_events: Vec<RawVramEvent>,
    pub kosm_region_events: Vec<RawKosmRegionEvent>,
    pub faults: super::etw_render::Faults,
    pub ways: super::etw_render::Ways,
    pub drops: EtwDropStats,
    /// At some time there were more processes than graphics' events can be captured of.
    pub has_unwatched: bool,
    /// Runtime ETW failures observed during this capture (e.g. provider enable or consumer exit).
    pub etw_errors: Vec<String>,
    /// True when a runtime ETW failure left this capture blind to kernel or graphics events.
    pub etw_blind: bool,
    /// Elapsed time until each overlapping session confirmed delivery.
    pub drain_timing: Option<String>,
}

impl RawCapture {
    pub fn owns(&self, pid: u32, at: u64) -> bool {
        at > self.started
            && self.pids.contains(&pid)
            && self.born.get(&pid).is_none_or(|&born| at > born)
            && self.exited.get(&pid).is_none_or(|&end| at <= end)
    }

    pub fn retire(&mut self, pid: u32, at: u64) {
        if self.pids.contains(&pid) {
            self.exited.entry(pid).and_modify(|end| *end = (*end).min(at)).or_insert(at);
        }
    }

    pub fn expire(&mut self, now: u64, freq: u64) {
        self.early.retain(|&(_, at, _)| now.saturating_sub(at) <= freq.saturating_mul(5));
    }

    pub fn needs_admission(&self, pid: u32, polled: bool) -> bool {
        !self.pids.contains(&pid) || (!polled && self.exited.contains_key(&pid))
    }

    pub fn admit_snapshot(&mut self, pid: u32, born: Option<u64>, now: u64, freq: u64) {
        // An old poll can be consumed after the job reported the exit.
        // Failure to open the process is no evidence for a new lifetime.
        if born.is_some() || !self.pids.contains(&pid) {
            self.admit(pid, born.unwrap_or(now), now, freq);
        }
    }

    pub fn admit(&mut self, pid: u32, born: u64, now: u64, freq: u64) -> bool {
        if !self.pids.insert(pid) {
            if self.exited.get(&pid).is_some_and(|&end| born > end) {
                // frame.times and frame.way share one timeline per PID.
                self.record_etw_fault("Windows reused a process ID in the command. Lens could only follow the first process with that ID");
            }
            return false;
        }
        self.born.insert(pid, born);
        self.expire(now, freq);
        self.early.retain(|(source, at, bytes)| {
            if *source != pid {
                return true;
            }
            if *at > born && *at > self.started {
                self.faults.driver_fault(pid, *at, bytes);
            }
            false
        });
        true
    }

    pub fn driver_fault(&mut self, pid: u32, at: u64, bytes: &[u8]) {
        if self.owns(pid, at) {
            self.faults.driver_fault(pid, at, bytes);
        } else if at > self.started
            && !self.pids.contains(&pid)
            && super::etw_render::Faults::decode_fault(bytes).is_some()
        {
            // Reserve room for short-lived children even if another program
            // produces more diagnostics than all the others combined.
            let own = self.early.iter().filter(|e| e.0 == pid).count();
            if own == 8 || self.early.len() == 64 {
                let victim = if own == 8 {
                    pid
                } else {
                    let mut counts = HashMap::new();
                    for &(source, _, _) in &self.early {
                        *counts.entry(source).or_insert(0u8) += 1;
                    }
                    // Oldest among the largest contributors.
                    self.early.iter().rev().max_by_key(|e| counts[&e.0]).unwrap().0
                };
                if let Some(i) = self.early.iter().position(|e| e.0 == victim) {
                    self.early.remove(i);
                }
            }
            self.early.push_back((pid, at, bytes[..bytes.len().min(127)].to_vec()));
        }
    }

    /// Marks this capture blind due to a runtime ETW failure, keeping each distinct reason once.
    pub fn record_etw_fault(&mut self, note: &str) {
        self.etw_blind = true;
        self.record_etw_note(note);
    }

    /// Missing optional driver events leave the kernel and DXGI usable.
    pub fn record_etw_note(&mut self, note: &str) {
        if !self.etw_errors.iter().any(|existing| existing == note) {
            self.etw_errors.push(note.to_owned());
        }
    }

    /// Counts an event of a frame or a thread that happened at `qpc`.
    pub fn fold(&mut self, pid: u32, qpc: u64, event: FoldEvent) {
        let Self { folder, places, modules, .. } = self;
        folder.push_for(pid, qpc, event, &mut |addrs| places.place_of(modules, addrs));
    }

    /// Counts the events that were still held, once no more can come.
    pub fn finish(&mut self) {
        let Self { folder, places, modules, .. } = self;
        folder.finish(&mut |addrs| places.place_of(modules, addrs));
        self.drops.raw_cap_drops = self.drops.raw_cap_drops.saturating_add(folder.dropped());
    }

    pub fn module_map(&self) -> ModuleMap {
        let mut map = ModuleMap::default();
        for module in &self.modules {
            let whole = self.image_paths.get(&module.pid).filter(|whole| {
                normalize_local_pe_path(&module.path).is_none()
                    && module_basename(&module.path).eq_ignore_ascii_case(&module_basename(whole))
            });
            map.insert(module.base, module.size, whole.unwrap_or(&module.path));
        }
        map
    }

    /// The addresses that names are needed for, those that matter most first and no more than `most`. Half of
    /// them at least are for the frames, if those have that many.
    pub fn addrs(&self, most: usize) -> Vec<u64> {
        let mut seen: HashMap<u64, u32> = HashMap::new();
        let allocated = self.vram_events.iter().flat_map(|event| &event.addrs);
        let in_regions = self.kosm_region_events.iter().flat_map(|event| &event.addrs);
        for &addr in allocated.chain(in_regions).filter(|&&addr| addr != 0) {
            if let Some(count) = seen.get_mut(&addr) {
                *count = count.saturating_add(1);
            } else if seen.len() < MAX_COUNTED {
                seen.insert(addr, 1);
            }
        }
        let mut allocated: Vec<(u64, u32)> = seen.into_iter().collect();
        allocated.sort_unstable_by_key(|&(addr, count)| (std::cmp::Reverse(count), addr));
        let mut addrs = self.folder.addrs(most.saturating_sub(allocated.len()).max(most / 2));
        let of_frames: HashSet<u64> = addrs.iter().copied().collect();
        addrs.extend(allocated.into_iter().map(|(addr, _)| addr).filter(|addr| !of_frames.contains(addr)));
        addrs.truncate(most);
        addrs
    }

    /// The frames' report, and that of the video memory if it was tracked.
    pub fn reports(
        self,
        names: &Names,
        sync: &ClockSync,
        track_vram: bool,
    ) -> (FrameProfileReport, Option<VramSummary>) {
        let mut stack_names = StackNames::of(names);
        let frames = self.folder.report(|addr| stack_names.frame_of(&[addr]));
        let named = |addrs: &[u64]| stack_names.frame_of(addrs);
        let vram = track_vram.then(|| replay_vram_events(self.vram_events, &self.pids, sync, named));
        (frames, vram)
    }
}

#[cfg(test)]
#[path = "correlate_tests.rs"]
mod tests;

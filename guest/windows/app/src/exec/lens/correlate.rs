//! What a run's raw ETW events come to: slow frames and what took the time, and who holds video memory.

use super::clock::qpc_to_unix_ns;
use super::etw_parse::{
    EtwDropStats, RawVramEvent, USER_MODE_ADDR_LIMIT, find_nearest_stack, replay_vram_events,
    select_sample_addrs,
};
use super::names::{Names, StackNames};
use super::symbols::{ModuleMap, module_basename, normalize_local_pe_path};
use guesthouse_guest_exec::ClockSync;
use guesthouse_lens_capture::{
    CSwitchRecord, CSwitchTracker, CpuSample, FrameCorrelator, FrameProfileReport, FrameWindow, VramSummary,
};
use std::collections::{HashMap, HashSet};

/// The most of each kind of event that is kept of one run.
pub const MAX_RAW_SAMPLES: usize = 65_536;
/// The most different addresses that are counted, to find the most frequent ones.
const MAX_COUNTED: usize = 262_144;
/// How far a stack's time may be from that of the event it is of.
const STACK_WITHIN_NS: u64 = 2_000_000;

#[derive(Debug, Clone)]
pub struct RawSample {
    pub qpc: u64,
    pub pid: u32,
    pub tid: u32,
    pub ip: u64,
    pub addrs: Vec<u64>,
}

#[derive(Debug, Clone)]
pub struct RawCSwitch {
    pub qpc: u64,
    pub old_pid: u32,
    pub old_tid: u32,
    pub new_pid: u32,
    pub new_tid: u32,
}

#[derive(Debug, Clone)]
pub struct RawStack {
    pub qpc: u64,
    pub tid: u32,
    pub addrs: Vec<u64>,
}

#[derive(Debug, Clone)]
pub struct RawModule {
    pub pid: u32,
    pub base: u64,
    pub size: u64,
    pub path: String,
}

/// All that was kept of one run, as it came.
#[derive(Debug, Default)]
pub struct RawCapture {
    /// Every process of the command that was seen.
    pub pids: HashSet<u32>,
    /// The whole paths of programs, for those that Windows' events only name.
    pub image_paths: HashMap<u32, String>,
    pub modules: Vec<RawModule>,
    pub present_qpc: Vec<u64>,
    pub samples: Vec<RawSample>,
    pub cswitches: Vec<RawCSwitch>,
    pub stacks: Vec<RawStack>,
    pub vram_events: Vec<RawVramEvent>,
    pub drops: EtwDropStats,
    /// At some time there were more processes than graphics' events can be captured of.
    pub has_unwatched: bool,
    /// Runtime ETW failures observed during this capture (e.g. provider enable or consumer exit).
    pub etw_errors: Vec<String>,
    /// True when a runtime ETW failure left this capture blind to kernel or graphics events.
    pub etw_blind: bool,
}

impl RawCapture {
    /// Marks this capture blind due to a runtime ETW failure, keeping each distinct reason once.
    pub fn record_etw_fault(&mut self, note: &str) {
        self.etw_blind = true;
        if !self.etw_errors.iter().any(|existing| existing == note) {
            self.etw_errors.push(note.to_owned());
        }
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

    /// The addresses that names are needed for, the most frequent ones first and no more than `most`.
    pub fn addrs(&self, most: usize) -> Vec<u64> {
        let sampled = self.samples.iter().flat_map(|sample| {
            let own = (sample.ip != 0 && sample.ip < USER_MODE_ADDR_LIMIT).then_some(sample.ip);
            sample.addrs.iter().copied().chain(own)
        });
        let walked = self.stacks.iter().flat_map(|stack| stack.addrs.iter().copied());
        let allocated = self.vram_events.iter().flat_map(|event| event.addrs.iter().copied());
        let mut seen: HashMap<u64, u32> = HashMap::new();
        for addr in sampled.chain(walked).chain(allocated).filter(|&addr| addr != 0) {
            if let Some(count) = seen.get_mut(&addr) {
                *count = count.saturating_add(1);
            } else if seen.len() < MAX_COUNTED {
                seen.insert(addr, 1);
            }
        }
        let mut addrs: Vec<(u64, u32)> = seen.into_iter().collect();
        addrs.sort_unstable_by_key(|&(addr, count)| (std::cmp::Reverse(count), addr));
        addrs.truncate(most);
        addrs.into_iter().map(|(addr, _)| addr).collect()
    }

    /// The frames' report, and that of the video memory if it was tracked.
    pub fn reports(
        self,
        names: &Names,
        sync: &ClockSync,
        slow_frame_ms: f64,
        track_vram: bool,
    ) -> (FrameProfileReport, Option<VramSummary>) {
        let mut stack_names = StackNames::of(names);
        let mut named = |addrs: &[u64]| stack_names.frame_of(addrs);
        let mut correlator = FrameCorrelator::new(slow_frame_ms);
        let mut presented: Vec<u64> = self.present_qpc.iter().map(|&qpc| qpc_to_unix_ns(qpc, sync)).collect();
        presented.sort_unstable();
        for (at, pair) in presented.windows(2).enumerate() {
            correlator.add_frame(FrameWindow { frame_id: at as u64 + 1, start_ns: pair[0], end_ns: pair[1] });
        }

        let mut stacks: HashMap<u32, Vec<(u64, Vec<u64>)>> = HashMap::new();
        for stack in self.stacks {
            stacks.entry(stack.tid).or_default().push((qpc_to_unix_ns(stack.qpc, sync), stack.addrs));
        }
        for of_thread in stacks.values_mut() {
            of_thread.sort_unstable_by_key(|&(ts_ns, _)| ts_ns);
        }
        let stack_at = |tid: u32, ts_ns: u64| {
            stacks.get(&tid).and_then(|of_thread| find_nearest_stack(of_thread, ts_ns, STACK_WITHIN_NS))
        };

        for sample in self.samples {
            let ts_ns = qpc_to_unix_ns(sample.qpc, sync);
            let addrs = select_sample_addrs(&sample.addrs, stack_at(sample.tid, ts_ns), sample.ip);
            let (pid, tid) = (sample.pid, sample.tid);
            correlator.add_sample(CpuSample { ts_ns, pid, tid, weight_ms: 1.0, frame: named(&addrs) });
        }

        // Windows hands over each processor's events in one piece, so they are out of order here.
        let mut cswitches = self.cswitches;
        cswitches.sort_unstable_by_key(|cswitch| cswitch.qpc);
        let mut tracker = CSwitchTracker::new(MAX_RAW_SAMPLES);
        for RawCSwitch { qpc, old_pid, old_tid, new_pid, new_tid } in cswitches {
            let ts_ns = qpc_to_unix_ns(qpc, sync);
            let frame = stack_at(old_tid, ts_ns).map(&mut named);
            let record = CSwitchRecord { ts_ns, old_pid, old_tid, new_pid, new_tid };
            tracker.on_cswitch(record, |pid| self.pids.contains(&pid), frame);
        }
        for span in tracker.into_spans() {
            correlator.add_off_cpu(span);
        }

        let vram = track_vram.then(|| replay_vram_events(self.vram_events, &self.pids, sync, named));
        (correlator.analyze(), vram)
    }
}

#[cfg(test)]
#[path = "correlate_tests.rs"]
mod tests;

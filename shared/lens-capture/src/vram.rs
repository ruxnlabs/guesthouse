//! Live VRAM allocation tracker across `DxgKrnl`/`Direct3D11` create and terminate events.
//!
//! Maintains `HashMap<(u32, u64), LiveAlloc>` keyed by `(pid, alloc_handle)` so steady-state
//! allocate/free churn stays near zero live bytes while leaked allocations surface immediately
//! with callstack attribution.

use crate::frames::FrameName;
use guesthouse_guest_exec::{DigestAlloc, DigestVram};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const MIB: u64 = 1024 * 1024;
const MAX_PEAK_LIVE_SNAPSHOT: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAlloc {
    pub bytes: u64,
    pub ts_ns: u64,
    /// The [representative frame](crate::representative_frame) of the callstack that made it.
    pub frame: FrameName,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocHotspot {
    pub frame: String,
    pub live_bytes: u64,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VramSummary {
    pub live_allocs: usize,
    pub live_bytes: u64,
    pub peak_bytes: u64,
    pub total_allocs: u64,
    pub total_frees: u64,
    pub cap_bytes: Option<u64>,
    pub cap_exceeded: bool,
    pub hotspots: Vec<AllocHotspot>,
}

impl VramSummary {
    pub fn to_digest_vram(&self) -> DigestVram {
        DigestVram {
            live_mb: Some(self.live_bytes / MIB),
            peak_mb: Some(self.peak_bytes / MIB),
            cap_mb: self.cap_bytes.map(|b| b / MIB),
            source: None,
        }
    }

    pub fn to_digest_allocs(&self, limit: usize) -> Vec<DigestAlloc> {
        self.hotspots
            .iter()
            .take(limit)
            .map(|h| DigestAlloc { frame: h.frame.clone(), mb: h.live_bytes / MIB, count: h.count })
            .collect()
    }

    pub fn to_event_data(&self) -> Value {
        json!({
            "live_allocs": self.live_allocs,
            "live_bytes": self.live_bytes,
            "peak_bytes": self.peak_bytes,
            "total_allocs": self.total_allocs,
            "total_frees": self.total_frees,
            "cap_bytes": self.cap_bytes,
            "cap_exceeded": self.cap_exceeded,
            "hotspots": self.hotspots.iter().take(10).map(|h| json!({
                "frame": h.frame,
                "live_bytes": h.live_bytes,
                "mb": h.live_bytes / MIB,
                "count": h.count,
            })).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Default)]
pub struct VramTracker {
    live: HashMap<(u32, u64), LiveAlloc>,
    /// What was live at the peak, once it is no longer all there.
    peak_live: HashMap<(u32, u64), LiveAlloc>,
    is_at_peak: bool,
    live_bytes: u64,
    peak_bytes: u64,
    total_allocs: u64,
    total_frees: u64,
    cap_bytes: Option<u64>,
    cap_exceeded: bool,
}

impl VramTracker {
    pub fn new(cap_bytes: Option<u64>) -> Self {
        Self { cap_bytes, ..Self::default() }
    }

    pub fn set_cap_bytes(&mut self, cap_bytes: Option<u64>) {
        self.cap_bytes = cap_bytes;
        if let Some(cap) = cap_bytes
            && (self.peak_bytes >= cap || self.live_bytes >= cap)
        {
            self.cap_exceeded = true;
        }
    }

    pub fn record_cap_exceeded(&mut self) {
        self.cap_exceeded = true;
    }

    /// Records a live allocation creation event.
    pub fn on_alloc(&mut self, pid: u32, handle: u64, bytes: u64, ts_ns: u64, frame: FrameName) {
        self.take_away(pid, handle);
        self.live.insert((pid, handle), LiveAlloc { bytes, ts_ns, frame });
        self.live_bytes = self.live_bytes.saturating_add(bytes);
        if self.live_bytes > self.peak_bytes {
            self.peak_bytes = self.live_bytes;
            self.is_at_peak = true;
            // A peak that grows on is not copied any more, so this is the last that can be.
            if self.live.len() == MAX_PEAK_LIVE_SNAPSHOT {
                self.peak_live = self.live.clone();
            }
        }
        self.total_allocs = self.total_allocs.saturating_add(1);
        if let Some(cap) = self.cap_bytes
            && self.live_bytes >= cap
        {
            self.cap_exceeded = true;
        }
    }

    /// Records an allocation termination/destruction event for an exact `(pid, handle)` pair.
    pub fn on_free(&mut self, pid: u32, handle: u64) {
        if self.take_away(pid, handle) {
            self.total_frees = self.total_frees.saturating_add(1);
        }
    }

    /// Records an allocation termination event, matching `(pid, handle)` first and falling back
    /// across all `tracked_pids` when the free event fired from System (PID 4) or a different PID
    /// than the creator.
    pub fn on_free_matching_pids(&mut self, pid: u32, handle: u64, tracked_pids: &HashSet<u32>) -> bool {
        if self.take_away(pid, handle) {
            self.total_frees = self.total_frees.saturating_add(1);
            return true;
        }
        let owner_pid = tracked_pids
            .iter()
            .copied()
            .find(|&candidate| candidate != pid && self.live.contains_key(&(candidate, handle)));
        if let Some(owner) = owner_pid
            && self.take_away(owner, handle)
        {
            self.total_frees = self.total_frees.saturating_add(1);
            return true;
        }
        false
    }

    /// Whether it was there. The peak is only copied when it is about to go down, and not with each allocation
    /// on the way up.
    fn take_away(&mut self, pid: u32, handle: u64) -> bool {
        let key = (pid, handle);
        if !self.live.contains_key(&key) {
            return false;
        }
        if std::mem::take(&mut self.is_at_peak) && self.live.len() <= MAX_PEAK_LIVE_SNAPSHOT {
            self.peak_live = self.live.clone();
        }
        let gone = self.live.remove(&key).map_or(0, |alloc| alloc.bytes);
        self.live_bytes = self.live_bytes.saturating_sub(gone);
        true
    }

    pub fn live_allocs(&self) -> usize {
        self.live.len()
    }

    pub fn live_bytes(&self) -> u64 {
        self.live_bytes
    }

    pub fn peak_bytes(&self) -> u64 {
        self.peak_bytes
    }

    pub fn summary(&self) -> VramSummary {
        let mut grouped: HashMap<&str, (u64, u64)> = HashMap::new();
        let source = if self.live_bytes > 0 || (!self.live.is_empty() && self.peak_bytes == 0) {
            &self.live
        } else {
            &self.peak_live
        };
        for alloc in source.values() {
            let entry = grouped.entry(&*alloc.frame).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(alloc.bytes);
            entry.1 = entry.1.saturating_add(1);
        }
        let mut hotspots: Vec<AllocHotspot> = grouped
            .into_iter()
            .map(|(frame, (live_bytes, count))| AllocHotspot { frame: frame.to_owned(), live_bytes, count })
            .collect();
        hotspots.sort_by(|a, b| {
            b.live_bytes
                .cmp(&a.live_bytes)
                .then_with(|| b.count.cmp(&a.count))
                .then_with(|| a.frame.cmp(&b.frame))
        });
        VramSummary {
            live_allocs: self.live.len(),
            live_bytes: self.live_bytes,
            peak_bytes: self.peak_bytes,
            total_allocs: self.total_allocs,
            total_frees: self.total_frees,
            cap_bytes: self.cap_bytes,
            cap_exceeded: self.cap_exceeded,
            hotspots,
        }
    }
}

#[cfg(test)]
#[path = "vram_tests.rs"]
mod tests;

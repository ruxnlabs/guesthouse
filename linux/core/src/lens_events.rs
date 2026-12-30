//! Optional, off-by-default host GPU event ring inside [`crate::Session`].
//!
//! When disabled (the default), [`LensEvents::record`] is a single branch and does not read the
//! clock or allocate. When enabled, events sit in a bounded ring until the daemon drains them into
//! its pre-opened JSONL file outside the message path's locks.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

/// Hard cap on buffered events before the oldest entry is dropped.
pub const LENS_EVENT_BUFFER_CAP: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    VramCapExceeded { wanted_bytes: u64, on_card_bytes: u64, cap_bytes: u64 },
    GpuFault { space: Option<u64>, stopped: bool },
    QueueTimeout { queue: u32, fence_value: u64 },
    PresentToken { context: u32, token: [u64; 3] },
    FrameDone { windows_frame: u64, present_time: u64, slot: Option<u32> },
    VmPaused,
    VmResumed { paused_ms: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StampedEvent {
    pub ts_ns: u64,
    pub event: SessionEvent,
}

#[derive(Debug, Default)]
pub struct LensEvents {
    enabled: bool,
    queue: VecDeque<StampedEvent>,
}

impl LensEvents {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.queue.clear();
        }
    }

    pub fn record(&mut self, make_event: impl FnOnce() -> SessionEvent) {
        if !self.enabled {
            return;
        }
        let ts_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
        if self.queue.len() >= LENS_EVENT_BUFFER_CAP {
            self.queue.pop_front();
        }
        self.queue.push_back(StampedEvent { ts_ns, event: make_event() });
    }

    pub fn drain(&mut self) -> Vec<StampedEvent> {
        self.queue.drain(..).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_by_default_and_emits_nothing() {
        let mut events = LensEvents::new();
        assert!(!events.is_enabled());
        events.record(|| panic!("should not run when disabled"));
        assert!(events.drain().is_empty());
    }

    #[test]
    fn enabled_records_and_drops_oldest_past_cap() {
        let mut events = LensEvents::new();
        events.set_enabled(true);
        for i in 0..(LENS_EVENT_BUFFER_CAP as u64 + 5) {
            events.record(|| SessionEvent::QueueTimeout { queue: 1, fence_value: i });
        }
        let drained = events.drain();
        assert_eq!(drained.len(), LENS_EVENT_BUFFER_CAP);
        assert_eq!(drained.first().unwrap().event, SessionEvent::QueueTimeout { queue: 1, fence_value: 5 });
        assert_eq!(
            drained.last().unwrap().event,
            SessionEvent::QueueTimeout { queue: 1, fence_value: LENS_EVENT_BUFFER_CAP as u64 + 4 }
        );
        assert!(events.drain().is_empty());
    }

    #[test]
    fn disabling_clears_buffered_events() {
        let mut events = LensEvents::new();
        events.set_enabled(true);
        events.record(|| SessionEvent::VmPaused);
        events.set_enabled(false);
        assert!(events.drain().is_empty());
    }
}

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
    /// `skipped` is how many refusals before this one have no event, as they came too close to another.
    VramCapExceeded {
        wanted_bytes: u64,
        on_card_bytes: u64,
        cap_bytes: u64,
        skipped: u64,
    },
    GpuFault {
        space: Option<u64>,
        stopped: bool,
    },
    QueueTimeout {
        queue: u32,
        fence_value: u64,
    },
    PresentToken {
        context: u32,
        token: [u64; 3],
    },
    FrameDone {
        windows_frame: u64,
        present_time: u64,
        slot: Option<u32>,
    },
    VmPaused,
    VmResumed {
        paused_ms: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StampedEvent {
    pub ts_ns: u64,
    /// Host `CLOCK_MONOTONIC` timestamp in nanoseconds for pause-safe frame delta rollups.
    pub mono_ns: u64,
    pub event: SessionEvent,
}

/// Host `CLOCK_MONOTONIC` timestamp in nanoseconds.
pub fn monotonic_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `CLOCK_MONOTONIC` is a standard Linux clock ID and `ts` is writable.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec.max(0) as u64)
}

/// Refusals over the video cap closer to each other than this share an event, as a guest that is out of video
/// memory may ask again for each thing it draws.
const CAP_EVENT_INTERVAL_NS: u64 = 1_000_000_000;

#[derive(Debug, Default)]
pub struct LensEvents {
    enabled: bool,
    queue: VecDeque<StampedEvent>,
    /// When the last refusal that has an event came, on the monotonic clock.
    cap_event_ns: Option<u64>,
    /// The latest refusal since, which gets its event once the interval is over.
    held_refusal: Option<StampedEvent>,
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
            *self = Self::default();
        }
    }

    pub fn record(&mut self, make_event: impl FnOnce() -> SessionEvent) {
        if !self.enabled {
            return;
        }
        self.push(stamped(make_event()));
    }

    /// Records that a request went over the video cap, at most once in [`CAP_EVENT_INTERVAL_NS`].
    pub fn record_over_cap(&mut self, wanted_bytes: u64, on_card_bytes: u64, cap_bytes: u64) {
        if !self.enabled {
            return;
        }
        let event = SessionEvent::VramCapExceeded { wanted_bytes, on_card_bytes, cap_bytes, skipped: 0 };
        self.refused(stamped(event));
    }

    fn refused(&mut self, mut refusal: StampedEvent) {
        if let Some(StampedEvent { event: SessionEvent::VramCapExceeded { skipped: before, .. }, .. }) =
            self.held_refusal.take()
            && let SessionEvent::VramCapExceeded { skipped, .. } = &mut refusal.event
        {
            *skipped = before + 1;
        }
        self.held_refusal = Some(refusal);
        self.release_refusal(refusal.mono_ns);
    }

    /// Gives the held refusal its event, if the last one is long enough ago.
    fn release_refusal(&mut self, now_ns: u64) {
        let too_soon =
            self.cap_event_ns.is_some_and(|last| now_ns.saturating_sub(last) < CAP_EVENT_INTERVAL_NS);
        if !too_soon && let Some(refusal) = self.held_refusal.take() {
            self.cap_event_ns = Some(now_ns);
            self.push(refusal);
        }
    }

    fn push(&mut self, event: StampedEvent) {
        if self.queue.len() >= LENS_EVENT_BUFFER_CAP {
            self.queue.pop_front();
        }
        self.queue.push_back(event);
    }

    pub fn drain(&mut self) -> Vec<StampedEvent> {
        if self.held_refusal.is_some() {
            self.release_refusal(monotonic_ns());
        }
        self.queue.drain(..).collect()
    }
}

fn stamped(event: SessionEvent) -> StampedEvent {
    let ts_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
    StampedEvent { ts_ns, mono_ns: monotonic_ns(), event }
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
    fn refusals_over_the_cap_share_an_event_a_second_and_none_is_lost_count_of() {
        const MS: u64 = 1_000_000;
        let refusal = |ms: u64| StampedEvent {
            ts_ns: ms * MS,
            mono_ns: ms * MS,
            event: SessionEvent::VramCapExceeded {
                wanted_bytes: ms,
                on_card_bytes: 1,
                cap_bytes: 1,
                skipped: 0,
            },
        };
        let mut events = LensEvents::new();
        events.set_enabled(true);
        // A thousand a second, for three and a half seconds.
        (0..3_500).for_each(|ms| events.refused(refusal(ms)));
        let seen = |events: &mut LensEvents| -> Vec<(u64, u64)> {
            let queue = events.queue.drain(..);
            queue
                .map(|event| match event.event {
                    SessionEvent::VramCapExceeded { wanted_bytes, skipped, .. } => (wanted_bytes, skipped),
                    other => panic!("{other:?}"),
                })
                .collect()
        };
        assert_eq!(seen(&mut events), [(0, 0), (1_000, 999), (2_000, 999), (3_000, 999)]);
        events.release_refusal(3_999 * MS);
        assert_eq!(seen(&mut events), []);
        // The rest has its event though no refusal follows.
        events.release_refusal(4_000 * MS);
        assert_eq!(seen(&mut events), [(3_499, 498)]);
        events.release_refusal(9_000 * MS);
        assert_eq!(seen(&mut events), []);
    }

    #[test]
    fn disabling_clears_buffered_events() {
        let mut events = LensEvents::new();
        events.set_enabled(true);
        events.record(|| SessionEvent::VmPaused);
        events.set_enabled(false);
        assert!(events.drain().is_empty());
    }

    #[test]
    fn monotonic_clock_is_non_decreasing() {
        let a = monotonic_ns();
        let b = monotonic_ns();
        assert!(a > 0 && b >= a, "a={a}, b={b}");
    }
}

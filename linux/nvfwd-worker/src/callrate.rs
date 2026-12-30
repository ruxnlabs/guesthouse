// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The bucket is stored as the time at which the last reservation matures.
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_CALL_RATE: u32 = 20_000;
pub const DEFAULT_MAX_CALL_BURST: u32 = 200_000;

pub struct CallRate {
    start: Instant,
    call_ns: u64,
    burst_ns: u64,
    next: AtomicU64,
    pub throttled: AtomicU64,
}

impl CallRate {
    pub fn new(rate: u32, burst: u32) -> Self {
        let call_ns = 1_000_000_000u64.checked_div(rate.into()).unwrap_or(0);
        Self {
            start: Instant::now(),
            call_ns,
            burst_ns: call_ns * u64::from(burst),
            next: AtomicU64::new(0),
            throttled: AtomicU64::new(0),
        }
    }

    pub fn wait_ns(&self, now: u64) -> u64 {
        if self.call_ns == 0 {
            return 0;
        }
        let reserve = |next: u64| next.max(now).saturating_add(self.call_ns);
        let old =
            self.next.try_update(Ordering::Relaxed, Ordering::Relaxed, |next| Some(reserve(next))).unwrap();
        reserve(old).saturating_sub(now).saturating_sub(self.burst_ns)
    }

    pub fn throttle(&self) {
        let wait = self.wait_ns(self.start.elapsed().as_nanos() as u64);
        if wait != 0 {
            self.throttled.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(Duration::from_nanos(wait));
        }
    }
}

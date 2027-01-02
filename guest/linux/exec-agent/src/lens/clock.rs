//! Bracketed guest wall-clock (`CLOCK_REALTIME`) and monotonic (`CLOCK_MONOTONIC`) clock sync,
//! with exact ARM64 `CNTVCT_EL0` / `CNTFRQ_EL0` alignment when available.

use guesthouse_guest_exec::ClockSync;

/// Nanoseconds per second, matching Linux `CLOCK_MONOTONIC` timestamps and Mesa's present feed.
pub const CLOCK_HZ: u64 = 1_000_000_000;

/// Converts a guest monotonic reading (`qpc`) to guest Unix nanoseconds using a [`ClockSync`].
pub fn qpc_to_unix_ns(qpc: u64, sync: &ClockSync) -> u64 {
    if sync.qpc_freq == 0 {
        return sync.guest_start_ns;
    }
    if qpc >= sync.qpc_start {
        let delta_ticks = u128::from(qpc - sync.qpc_start);
        let delta_ns = (delta_ticks.saturating_mul(1_000_000_000)) / u128::from(sync.qpc_freq);
        sync.guest_start_ns.saturating_add(u64::try_from(delta_ns).unwrap_or(u64::MAX))
    } else {
        let delta_ticks = u128::from(sync.qpc_start - qpc);
        let delta_ns = (delta_ticks.saturating_mul(1_000_000_000)) / u128::from(sync.qpc_freq);
        sync.guest_start_ns.saturating_sub(u64::try_from(delta_ns).unwrap_or(u64::MAX))
    }
}

/// One bracketed reading of `CLOCK_REALTIME` and optional `CNTVCT_EL0` between two
/// `CLOCK_MONOTONIC` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub wall: u64,
    pub qpc: u64,
    pub width: u64,
    pub counter: Option<(u64, u64)>,
}

impl Sample {
    pub fn between(before: u64, wall: u64, counter: Option<(u64, u64)>, after: u64) -> Self {
        let Some(width) = after.checked_sub(before) else {
            return Self { wall, qpc: before, width: u64::MAX, counter: None };
        };
        Self { wall, qpc: before + width / 2, width, counter }
    }

    /// Half the bracket rounded up, plus one tick on each clock for quantization.
    fn error_ns(self, freq: u64, counter_freq: u64) -> u64 {
        let ticks = self.width.div_ceil(2) + 1;
        let qpc = (u128::from(ticks) * 1_000_000_000).div_ceil(u128::from(freq));
        u64::try_from(qpc + 1_000_000_000u128.div_ceil(u128::from(counter_freq))).unwrap_or(u64::MAX)
    }
}

/// Takes 8 samples and keeps the one with the tightest monotonic bracket.
pub fn best_of_eight(mut read: impl FnMut() -> Sample) -> Sample {
    (0..8).map(|_| read()).min_by_key(|s| s.width).expect("eight samples is non-empty")
}

/// Bracketed start/end pair producing a validated [`ClockSync`].
#[derive(Debug, Clone, Copy)]
pub struct ClockBracket {
    start: Sample,
    freq: u64,
}

impl ClockBracket {
    pub fn from_start(start: Sample, freq: u64) -> Self {
        Self { start, freq }
    }

    #[cfg(target_os = "linux")]
    pub fn start() -> Self {
        Self::from_start(sample_bracketed(), CLOCK_HZ)
    }

    #[cfg(target_os = "linux")]
    pub fn finish(&self) -> ClockSync {
        self.finish_at(sample_bracketed())
    }

    pub fn finish_at(&self, end: Sample) -> ClockSync {
        let mut sync = ClockSync {
            guest_start_ns: self.start.wall,
            guest_end_ns: end.wall.max(self.start.wall),
            qpc_freq: self.freq,
            qpc_start: self.start.qpc,
            qpc_end: end.qpc.max(self.start.qpc),
            ..ClockSync::default()
        };
        if let (Some((a, freq)), Some((b, last_freq))) = (self.start.counter, end.counter)
            && freq == last_freq
            && freq != 0
            && b >= a
            && self.freq != 0
            && end.qpc >= self.start.qpc
        {
            let start_err = self.start.error_ns(self.freq, freq);
            let end_err = end.error_ns(self.freq, freq);
            let elapsed = |ticks: u64, hz: u64| u128::from(ticks) * 1_000_000_000 / u128::from(hz);
            let qpc = elapsed(end.qpc - self.start.qpc, self.freq);
            let counter = elapsed(b - a, freq);
            // Linux CLOCK_MONOTONIC is NTP/chrony-slewed (typically 10-500 ppm, though chronyd
            // can slew faster via tick adjustment), whereas CNTVCT_EL0 is the unslewed
            // architectural counter. Allow up to 1000 ppm beyond sampling error so normal NTP
            // slew preserves exact counter alignment (with rate scaling in lens-join), while
            // faster slews, jumps, VM pauses, or stopped clocks fall back to estimated sync.
            let tolerance = u128::from(start_err) + u128::from(end_err) + qpc / 1_000;
            if qpc.abs_diff(counter) > tolerance {
                return sync;
            }
            sync.counter_start = Some(a);
            sync.counter_end = Some(b);
            sync.counter_freq = Some(freq);
        }
        sync
    }
}

#[cfg(target_os = "linux")]
fn clock_gettime_ns(clock_id: libc::clockid_t) -> u64 {
    // SAFETY: `timespec` is plain integers and all-zero is valid.
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: `ts` is a valid out-pointer.
    let rc = unsafe { libc::clock_gettime(clock_id, &raw mut ts) };
    if rc != 0 || ts.tv_sec < 0 || ts.tv_nsec < 0 {
        return 0;
    }
    (ts.tv_sec as u64).saturating_mul(CLOCK_HZ).saturating_add(ts.tv_nsec as u64)
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn read_counter() -> Option<(u64, u64)> {
    let ticks: u64;
    let freq: u64;
    // SAFETY: ARM64 Linux exposes the virtual timer counter and frequency to EL0.
    // ISBs keep the reads ordered strictly inside the surrounding CLOCK_MONOTONIC bracket.
    unsafe {
        std::arch::asm!(
            "isb",
            "mrs {ticks}, cntvct_el0",
            "mrs {freq}, cntfrq_el0",
            "isb",
            ticks = out(reg) ticks,
            freq = out(reg) freq,
            options(nostack, preserves_flags),
        );
    }
    (freq != 0).then_some((ticks, freq))
}

#[cfg(all(target_os = "linux", not(target_arch = "aarch64")))]
fn read_counter() -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn sample_bracketed() -> Sample {
    best_of_eight(|| {
        let before = clock_gettime_ns(libc::CLOCK_MONOTONIC);
        let wall = clock_gettime_ns(libc::CLOCK_REALTIME);
        let counter = read_counter();
        Sample::between(before, wall, counter, clock_gettime_ns(libc::CLOCK_MONOTONIC))
    })
}

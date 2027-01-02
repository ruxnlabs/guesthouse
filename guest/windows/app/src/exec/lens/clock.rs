//! Bracketed guest wall-clock (`GetSystemTimePreciseAsFileTime`) and QPC clock synchronization.

use guesthouse_guest_exec::ClockSync;
use std::time::SystemTime;

/// 100-nanosecond ticks between 1601-01-01 (Windows FILETIME epoch) and 1970-01-01 (Unix epoch).
pub const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// Converts a 64-bit Windows FILETIME tick count (100 ns since 1601-01-01) to Unix nanoseconds.
pub fn filetime_ticks_to_unix_ns(ticks: u64) -> u64 {
    ticks.saturating_sub(FILETIME_UNIX_EPOCH_TICKS).saturating_mul(100)
}

/// Converts a guest QPC counter reading to guest Unix nanoseconds using a bracketed [`ClockSync`].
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

/// Latest possible QPC at process creation, using the QPC immediately
/// after reading wall time. Round the elapsed interval down, so a fault
/// on the uncertain boundary cannot be attributed to the new process.
pub fn creation_qpc(created_ns: u64, wall_ns: u64, after: u64, freq: u64) -> Option<u64> {
    let elapsed = u128::from(wall_ns.checked_sub(created_ns)?) * u128::from(freq) / 1_000_000_000;
    Some(after.saturating_sub(u64::try_from(elapsed).ok()?))
}

/// Current guest wall-clock timestamp in Unix nanoseconds.
#[cfg(windows)]
pub fn guest_now_ns() -> u64 {
    let mut ft = windows_sys::Win32::Foundation::FILETIME::default();
    // SAFETY: `ft` is a valid out-pointer.
    unsafe {
        windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime(&mut ft);
    }
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    filetime_ticks_to_unix_ns(ticks)
}

#[cfg(windows)]
pub fn query_qpc() -> u64 {
    let mut counter: i64 = 0;
    // SAFETY: `counter` is a valid out-pointer.
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut counter);
    }
    counter.max(0) as u64
}

#[cfg(windows)]
pub fn query_qpc_freq() -> u64 {
    let mut freq: i64 = 0;
    // SAFETY: `freq` is a valid out-pointer.
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut freq);
    }
    freq.max(0) as u64
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    wall: u64,
    qpc: u64,
    width: u64,
    counter: Option<(u64, u64)>,
}

impl Sample {
    fn between(before: u64, wall: u64, counter: Option<(u64, u64)>, after: u64) -> Self {
        let Some(width) = after.checked_sub(before) else {
            return Self { wall, qpc: before, width: u64::MAX, counter: None };
        };
        Self { wall, qpc: before + width / 2, width, counter }
    }

    /// Allow half the bracket rounded up, plus one tick on each clock for quantization.
    fn error_ns(self, freq: u64, counter_freq: u64) -> u64 {
        let ticks = self.width.div_ceil(2) + 1;
        let qpc = (u128::from(ticks) * 1_000_000_000).div_ceil(u128::from(freq));
        u64::try_from(qpc + 1_000_000_000u128.div_ceil(u128::from(counter_freq))).unwrap_or(u64::MAX)
    }
}

fn best_of_eight(mut read: impl FnMut() -> Sample) -> Sample {
    (0..8).map(|_| read()).min_by_key(|s| s.width).unwrap()
}

#[cfg(all(windows, target_arch = "aarch64"))]
fn counter() -> Option<(u64, u64)> {
    let ticks: u64;
    let freq: u64;
    // SAFETY: Windows on Arm exposes the virtual timer to EL0. ISBs keep its read inside
    // both QPC calls even on a core which can execute the reads out of order.
    unsafe {
        std::arch::asm!(
            "isb", "mrs {ticks}, cntvct_el0", "mrs {freq}, cntfrq_el0", "isb",
            ticks = out(reg) ticks, freq = out(reg) freq, options(nostack, preserves_flags)
        );
    }
    (freq != 0).then_some((ticks, freq))
}

#[cfg(windows)]
fn sample_bracketed() -> Sample {
    best_of_eight(|| {
        let before = query_qpc();
        let wall = guest_now_ns();
        #[cfg(target_arch = "aarch64")]
        let counter = counter();
        #[cfg(not(target_arch = "aarch64"))]
        let counter = None;
        Sample::between(before, wall, counter, query_qpc())
    })
}

pub struct ClockBracket {
    start: Sample,
    freq: u64,
}

impl ClockBracket {
    #[cfg(windows)]
    pub fn start() -> Self {
        Self { freq: query_qpc_freq(), start: sample_bracketed() }
    }

    #[cfg(windows)]
    pub fn start_qpc(&self) -> u64 {
        self.start.qpc
    }

    #[cfg(windows)]
    pub fn finish(&self) -> (ClockSync, Option<[u64; 2]>) {
        self.finish_at(sample_bracketed())
    }

    fn finish_at(&self, end: Sample) -> (ClockSync, Option<[u64; 2]>) {
        let mut sync = ClockSync {
            guest_start_ns: self.start.wall,
            guest_end_ns: end.wall.max(self.start.wall),
            qpc_freq: self.freq,
            qpc_start: self.start.qpc,
            qpc_end: end.qpc.max(self.start.qpc),
            ..ClockSync::default()
        };
        let mut error = None;
        if let (Some((a, freq)), Some((b, last_freq))) = (self.start.counter, end.counter)
            && freq == last_freq
            && freq != 0
            && b >= a
            && self.freq != 0
            && end.qpc >= self.start.qpc
        {
            let bounds = [self.start.error_ns(self.freq, freq), end.error_ns(self.freq, freq)];
            let elapsed = |ticks: u64, hz: u64| u128::from(ticks) * 1_000_000_000 / u128::from(hz);
            let qpc = elapsed(end.qpc - self.start.qpc, self.freq);
            let counter = elapsed(b - a, freq);
            // Both clocks should cover the same interval. Allow 10 ppm beyond
            // sampling error, but omit a pair spanning a jump or a stopped clock.
            let tolerance = u128::from(bounds[0]) + u128::from(bounds[1]) + qpc / 100_000;
            if qpc.abs_diff(counter) > tolerance {
                return (sync, None);
            }
            sync.counter_start = Some(a);
            sync.counter_end = Some(b);
            sync.counter_freq = Some(freq);
            error = Some(bounds);
        }
        (sync, error)
    }
}

/// The time now, in milliseconds of Unix time, which the agent and its worker both go by.
pub fn unix_ms() -> u64 {
    let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
#[path = "clock_tests.rs"]
mod tests;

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
fn query_qpc() -> u64 {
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

/// Captures a bracketed `(QPC, FILETIME)` pair by sampling QPC before and after FILETIME and
/// taking the midpoint so scheduling jitter is bounded.
#[cfg(windows)]
fn sample_bracketed() -> (u64, u64) {
    let q0 = query_qpc();
    let wall = guest_now_ns();
    let q1 = query_qpc();
    let mid = q0.saturating_add(q1.saturating_sub(q0) / 2);
    (wall, mid)
}

/// RAII-friendly start/end clock bracket for one Lens capture run.
#[cfg(windows)]
pub struct ClockBracket {
    guest_start_ns: u64,
    qpc_freq: u64,
    qpc_start: u64,
}

#[cfg(windows)]
impl ClockBracket {
    pub fn start() -> Self {
        let qpc_freq = query_qpc_freq();
        let (guest_start_ns, qpc_start) = sample_bracketed();
        Self { guest_start_ns, qpc_freq, qpc_start }
    }

    pub fn finish(&self) -> ClockSync {
        let (guest_end_ns, qpc_end) = sample_bracketed();
        ClockSync {
            guest_start_ns: self.guest_start_ns,
            guest_end_ns: guest_end_ns.max(self.guest_start_ns),
            qpc_freq: self.qpc_freq,
            qpc_start: self.qpc_start,
            qpc_end: qpc_end.max(self.qpc_start),
            ..ClockSync::default()
        }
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

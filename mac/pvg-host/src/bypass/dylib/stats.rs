// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Periodic counter reporting for `libkosm_host.dylib` (`GUESTHOUSE_KOSM_STATS_MS`).

use super::Handle;
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `struct kosm_host_stats` of kosm_host.h.
#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub passes: u64,
    pub sleeps: u64,
    pub doorbells: u64,
    pub records: u64,
    pub kernel_records: u64,
    pub stream_records: u64,
    pub commits: u64,
    pub completed: u64,
    pub irqs: u64,
    pub refused: u64,
    pub refusals: u64,
    pub contexts: u64,
    pub ring_cpu_ns: u64,
    pub encode_cpu_ns: u64,
    pub threads_cpu_ns: u64,
}

pub(super) type StatsFn = unsafe extern "C" fn(*mut c_void, *mut Stats);

/// One line of the counters every `every` while they move, until `stop`.
pub(super) fn report(
    host: Handle,
    stats: StatsFn,
    every: Duration,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        #[cfg(target_os = "macos")]
        // SAFETY: sets QoS class of this debug telemetry thread only; no invariants affected.
        unsafe {
            let _ = libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
        }
        let host = host;
        let mut last = Stats::default();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(every);
            let mut now = Stats::default();
            // SAFETY: `host` is live until the reporter is joined (Drop).
            unsafe { stats(host.0, &mut now) };
            if now.passes == last.passes && now.commits == last.commits {
                continue;
            }
            eprintln!(
                "pvg-host: kosm stats unix={:.3} passes {} sleeps {} doorbells {} records {} kernel {} stream {} \
                 commits {} completed {} irqs {} refused {} refusals {} contexts {} ring_cpu_ns {} \
                 encode_cpu_ns {} threads_cpu_ns {}",
                SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |since| since.as_secs_f64()),
                now.passes,
                now.sleeps,
                now.doorbells,
                now.records,
                now.kernel_records,
                now.stream_records,
                now.commits,
                now.completed,
                now.irqs,
                now.refused,
                now.refusals,
                now.contexts,
                now.ring_cpu_ns,
                now.encode_cpu_ns,
                now.threads_cpu_ns
            );
            last = now;
        }
    })
}

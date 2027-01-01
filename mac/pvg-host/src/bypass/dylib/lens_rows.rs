// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Background drainer thread for optional `kosm_host_lens_set` / `kosm_host_lens_read` symbols
//! (Interface 1), writing batched rows with clock lines into `<run_dir>/lens-gpu.bin`.

use super::Handle;
use crate::lens::LensHandle;
use guesthouse_helper_mac::lens_ask::{KOSM_HOST_LENS_OFF, KosmLensRow};
use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(super) type LensSetFn = unsafe extern "C" fn(*mut c_void, u32, u32);
pub(super) type LensReadFn = unsafe extern "C" fn(*mut c_void, *mut KosmLensRow, u32, *mut u64) -> u32;

/// Optional Interface 1 Lens row symbols resolved from `libkosm_host.dylib`.
#[derive(Clone, Copy)]
pub(super) struct LensSymbols {
    set: LensSetFn,
    read: LensReadFn,
}

impl LensSymbols {
    pub(super) fn load(handle: *mut c_void) -> Option<Self> {
        let set = super::symbol(handle, c"kosm_host_lens_set").ok()?;
        let read = super::symbol(handle, c"kosm_host_lens_read").ok()?;
        Some(Self { set, read })
    }

    pub(super) fn start_drainer(self, host: Handle, lens: &LensHandle) -> Option<LensDrainer> {
        if !lens.has_gpu_ring() {
            return None;
        }
        LensDrainer::start(host, self.set, self.read, lens.clone())
    }
}

/// Rows read per `kosm_host_lens_read` call (512 × 96 = 48 KiB).
const DRAIN_BATCH_CAP: usize = 512;
/// Poll interval while active: 5 ms handles 5,000+ commits/s (25 rows/tick) with wide margin;
/// full batches loop immediately without sleeping.
const DRAIN_INTERVAL: Duration = Duration::from_millis(5);
/// Refresh the clock line even during idle stretches so wall/mach/counter_offset stays current.
const CLOCK_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
/// Upper bound on final drain iterations when stopping so shutdown stays bounded.
const MAX_FINAL_DRAIN_BATCHES: usize = 64;

/// Owns the `"kosm-lens-rows"` drainer thread; stopped and joined strictly before `kosm_host_stop`.
pub(super) struct LensDrainer {
    stop: Arc<AtomicBool>,
    lens: LensHandle,
    thread: Option<JoinHandle<()>>,
}

impl LensDrainer {
    pub(super) fn start(host: Handle, set: LensSetFn, read: LensReadFn, lens: LensHandle) -> Option<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let bg_stop = Arc::clone(&stop);
        let bg_lens = lens.clone();
        match thread::Builder::new().name("kosm-lens-rows".to_owned()).spawn(move || {
            run_drainer(host, set, read, bg_lens, bg_stop);
        }) {
            Ok(thread) => Some(Self { stop, lens, thread: Some(thread) }),
            Err(why) => {
                eprintln!("pvg-host: lens: could not start GPU row drainer thread: {why}");
                None
            }
        }
    }

    pub(super) fn stop_and_join(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.lens.notify_ask_wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for LensDrainer {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

fn drain_once(
    host: &Handle,
    read: LensReadFn,
    lens: &LensHandle,
    buf: &mut [KosmLensRow],
    depth: u32,
    last_lost: &mut u64,
) -> usize {
    let mut lost = *last_lost;
    // SAFETY: `host.0` is live until this thread is joined before `kosm_host_stop`, `buf` is
    // writable for `buf.len()` `KosmLensRow` elements, and `lost` is valid writable storage.
    let raw_count = unsafe { read(host.0, buf.as_mut_ptr(), buf.len() as u32, &raw mut lost) };
    let count = (raw_count as usize).min(buf.len());
    let lost_changed = lost != *last_lost;
    *last_lost = lost;
    if count > 0 || lost_changed {
        lens.write_gpu_batch(depth, lost, &buf[..count]);
    }
    count
}

fn drain_remaining(
    host: &Handle,
    read: LensReadFn,
    lens: &LensHandle,
    buf: &mut [KosmLensRow],
    depth: u32,
    last_lost: &mut u64,
) {
    for _ in 0..MAX_FINAL_DRAIN_BATCHES {
        let count = drain_once(host, read, lens, buf, depth, last_lost);
        if count < buf.len() {
            break;
        }
    }
}

fn run_drainer(host: Handle, set: LensSetFn, read: LensReadFn, lens: LensHandle, stop: Arc<AtomicBool>) {
    // SAFETY: sets QoS class of this background telemetry thread only; no invariants affected.
    unsafe {
        let _ = libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let mut current_level = KOSM_HOST_LENS_OFF;
    let mut current_pid = 0u32;
    let mut last_lost = 0u64;
    let mut last_clock_write = Instant::now() - CLOCK_REFRESH_INTERVAL;
    let mut last_counter_offset = lens.counter_offset();
    let mut buf = vec![KosmLensRow::default(); DRAIN_BATCH_CAP];

    loop {
        let stopping = stop.load(Ordering::Acquire);
        let (target_level, target_pid) = if stopping { (KOSM_HOST_LENS_OFF, 0) } else { lens.current_ask() };

        if (target_level, target_pid) != (current_level, current_pid) {
            let was_on = current_level != KOSM_HOST_LENS_OFF;
            // SAFETY: `host.0` is live until this thread exits and is joined before `kosm_host_stop`.
            unsafe { set(host.0, target_level, target_pid) };
            current_level = target_level;
            current_pid = target_pid;
            if current_level != KOSM_HOST_LENS_OFF {
                // Record an immediate clock calibration line at activation / depth change.
                lens.write_gpu_batch(current_level, last_lost, &[]);
                last_clock_write = Instant::now();
                last_counter_offset = lens.counter_offset();
            } else if was_on {
                // Finish draining all rows produced before switching off or stopping.
                drain_remaining(&host, read, &lens, &mut buf, KOSM_HOST_LENS_OFF, &mut last_lost);
            }
        }

        if stopping {
            return;
        }

        if current_level == KOSM_HOST_LENS_OFF {
            lens.wait_ask_change(&stop, current_level, current_pid);
            continue;
        }

        let count = drain_once(&host, read, &lens, &mut buf, current_level, &mut last_lost);
        let now = Instant::now();
        let cur_offset = lens.counter_offset();
        if count > 0 {
            last_clock_write = now;
            last_counter_offset = cur_offset;
        } else if cur_offset != last_counter_offset
            || now.duration_since(last_clock_write) >= CLOCK_REFRESH_INTERVAL
        {
            lens.write_gpu_batch(current_level, last_lost, &[]);
            last_clock_write = now;
            last_counter_offset = cur_offset;
        }

        if count < buf.len() {
            lens.wait_ask_timeout(&stop, current_level, current_pid, DRAIN_INTERVAL);
        }
    }
}

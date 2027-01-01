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
/// Refresh the clock line during active idle stretches so end-of-command waits see a fresh
/// timestamp promptly (< 50 ms) and `counter_offset` shifts are captured quickly.
const CLOCK_REFRESH_INTERVAL: Duration = Duration::from_millis(50);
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
        lens.set_drainer_attached(true);
        match thread::Builder::new().name("kosm-lens-rows".to_owned()).spawn(move || {
            run_drainer(host, set, read, bg_lens, bg_stop);
        }) {
            Ok(thread) => Some(Self { stop, lens, thread: Some(thread) }),
            Err(why) => {
                lens.set_drainer_attached(false);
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

struct DrainState {
    host: Handle,
    read: LensReadFn,
    lens: LensHandle,
    buf: Vec<KosmLensRow>,
    last_lost: u64,
}

impl DrainState {
    fn drain_once(&mut self, depth: u32, ack_seq: u64, force_clock: bool) -> usize {
        let mut lost = self.last_lost;
        // SAFETY: `self.host.0` is live until this thread is joined before `kosm_host_stop`,
        // `self.buf` is writable for `self.buf.len()` `KosmLensRow` elements, and `lost` is valid.
        let raw_count =
            unsafe { (self.read)(self.host.0, self.buf.as_mut_ptr(), self.buf.len() as u32, &raw mut lost) };
        let count = (raw_count as usize).min(self.buf.len());
        let lost_changed = lost != self.last_lost;
        self.last_lost = lost;
        if count > 0 || lost_changed || force_clock {
            self.lens.write_gpu_batch_with_ack(depth, lost, &self.buf[..count], ack_seq);
        }
        count
    }

    fn drain_remaining(&mut self, depth: u32, ack_seq: u64) {
        for i in 0..MAX_FINAL_DRAIN_BATCHES {
            let count = self.drain_once(depth, ack_seq, i == 0);
            if count < self.buf.len() {
                break;
            }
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
    let mut acked_seq = 0u64;
    let mut last_clock_write = Instant::now() - CLOCK_REFRESH_INTERVAL;
    let mut last_counter_offset = lens.counter_offset();
    let mut drainer = DrainState {
        host,
        read,
        lens: lens.clone(),
        buf: vec![KosmLensRow::default(); DRAIN_BATCH_CAP],
        last_lost: 0,
    };

    loop {
        let stopping = stop.load(Ordering::Acquire);
        let (target_level, target_pid, target_seq) =
            if stopping { (KOSM_HOST_LENS_OFF, 0, acked_seq) } else { lens.current_ask() };

        if (target_level, target_pid) != (current_level, current_pid) {
            let was_on = current_level != KOSM_HOST_LENS_OFF;
            // SAFETY: `drainer.host.0` is live until this thread exits and is joined before `kosm_host_stop`.
            unsafe { set(drainer.host.0, target_level, target_pid) };
            current_level = target_level;
            current_pid = target_pid;
            if current_level != KOSM_HOST_LENS_OFF {
                // Drain any pending rows and publish an immediate clock calibration + ack_ask_seq.
                drainer.drain_once(current_level, target_seq, true);
                acked_seq = target_seq;
                last_clock_write = Instant::now();
                last_counter_offset = lens.counter_offset();
            } else if was_on {
                // Finish draining all rows produced before switching off or stopping.
                drainer.drain_remaining(KOSM_HOST_LENS_OFF, target_seq);
                acked_seq = target_seq;
            }
        } else if target_seq != acked_seq && current_level != KOSM_HOST_LENS_OFF {
            // End-of-command flush or new concurrent lease: drain all available rows now and
            // publish a fresh clock line carrying `ack_ask_seq = target_seq`.
            drainer.drain_remaining(current_level, target_seq);
            acked_seq = target_seq;
            last_clock_write = Instant::now();
            last_counter_offset = lens.counter_offset();
        }

        if stopping {
            lens.set_drainer_attached(false);
            return;
        }

        if current_level == KOSM_HOST_LENS_OFF {
            lens.wait_ask_change(&stop, current_level, current_pid, acked_seq);
            continue;
        }

        let count = drainer.drain_once(current_level, acked_seq, false);
        let now = Instant::now();
        let cur_offset = lens.counter_offset();
        if count > 0 {
            last_clock_write = now;
            last_counter_offset = cur_offset;
        } else if cur_offset != last_counter_offset
            || now.duration_since(last_clock_write) >= CLOCK_REFRESH_INTERVAL
        {
            lens.write_gpu_batch_with_ack(current_level, drainer.last_lost, &[], acked_seq);
            last_clock_write = now;
            last_counter_offset = cur_offset;
        }

        if count < drainer.buf.len() {
            lens.wait_ask_timeout(&stop, current_level, current_pid, acked_seq, DRAIN_INTERVAL);
        }
    }
}

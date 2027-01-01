// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Regression tests for `LensDrainer` idle CPU usage and complete end-of-command drain acks.

use super::*;
use crate::lens::LensSession;
use guesthouse_helper_mac::lens_ask::{
    AskDepth, GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE, GpuRingBody, HandshakeWait, KOSM_HOST_LENS_COMMIT,
    KOSM_HOST_LENS_DEEP, KOSM_HOST_LENS_OFF, LensAskLease, mach_now_ns, read_gpu_ring_header,
    read_lens_gpu_ring,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gh-pvg-rows-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn thread_cpu_us(mach_port: u32) -> u64 {
    #[repr(C)]
    #[derive(Default)]
    struct TimeValue {
        seconds: i32,
        microseconds: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct ThreadBasicInfo {
        user_time: TimeValue,
        system_time: TimeValue,
        cpu_usage: i32,
        policy: i32,
        run_state: i32,
        flags: i32,
        suspend_count: i32,
        sleep_time: i32,
    }
    const THREAD_BASIC_INFO: u32 = 3;
    unsafe extern "C" {
        fn thread_info(
            target_act: u32,
            flavor: u32,
            thread_info_out: *mut i32,
            thread_info_out_cnt: *mut u32,
        ) -> i32;
    }
    let mut info = ThreadBasicInfo::default();
    let mut count = (std::mem::size_of::<ThreadBasicInfo>() / std::mem::size_of::<i32>()) as u32;
    // SAFETY: `info` matches Darwin `thread_basic_info_data_t` and `count` is its `natural_t` count.
    let kr =
        unsafe { thread_info(mach_port, THREAD_BASIC_INFO, (&raw mut info).cast::<i32>(), &raw mut count) };
    assert_eq!(kr, 0, "thread_info(THREAD_BASIC_INFO) failed with kern_return_t {kr}");
    let user_us = (info.user_time.seconds as u64) * 1_000_000 + (info.user_time.microseconds as u64);
    let sys_us = (info.system_time.seconds as u64) * 1_000_000 + (info.system_time.microseconds as u64);
    user_us + sys_us
}

struct IdleFakeHost {
    level: AtomicU32,
    reads: AtomicU64,
}

unsafe extern "C" fn idle_set(host: *mut c_void, level: u32, _pid: u32) {
    // SAFETY: `host` points to `IdleFakeHost` alive until drainer is dropped.
    let fake = unsafe { &*(host as *const IdleFakeHost) };
    fake.level.store(level, Ordering::Release);
}

unsafe extern "C" fn idle_read(
    host: *mut c_void,
    _rows: *mut KosmLensRow,
    _most: u32,
    lost: *mut u64,
) -> u32 {
    // SAFETY: `host` points to `IdleFakeHost` alive until drainer is dropped.
    let fake = unsafe { &*(host as *const IdleFakeHost) };
    fake.reads.fetch_add(1, Ordering::Relaxed);
    if !lost.is_null() {
        // SAFETY: `lost` is valid writable storage when non-null.
        unsafe { *lost = 0 };
    }
    0
}

fn assert_idle_cpu_below_one_percent(label: &str, fake: &IdleFakeHost, drainer: &LensDrainer) {
    // Give the drainer and flusher a brief moment to settle into OFF.
    let settle_deadline = Instant::now() + Duration::from_secs(2);
    while fake.level.load(Ordering::Acquire) != KOSM_HOST_LENS_OFF || drainer.mach_thread_port() == 0 {
        assert!(Instant::now() < settle_deadline, "{label}: drainer did not settle into OFF");
        thread::sleep(Duration::from_millis(10));
    }
    thread::sleep(Duration::from_millis(150));

    let port = drainer.mach_thread_port();
    let reads_before = fake.reads.load(Ordering::Relaxed);
    let wall_start = Instant::now();
    let cpu_start_us = thread_cpu_us(port);
    thread::sleep(Duration::from_secs(1));
    let cpu_us = thread_cpu_us(port).saturating_sub(cpu_start_us);
    let wall_us = wall_start.elapsed().as_micros() as u64;
    let reads_delta = fake.reads.load(Ordering::Relaxed).saturating_sub(reads_before);

    let pct = (cpu_us as f64) * 100.0 / (wall_us.max(1) as f64);
    assert_eq!(reads_delta, 0, "{label}: idle drainer called read {reads_delta} times while OFF");
    assert!(
        pct < 1.0,
        "{label}: idle drainer thread used {pct:.3}% of a core ({:.3} ms CPU in {:.1} ms wall) while OFF",
        cpu_us as f64 / 1000.0,
        wall_us as f64 / 1000.0
    );
}

#[test]
fn idle_drainer_uses_under_one_percent_cpu_after_all_off_transitions() {
    let dir = temp_dir("idle-cpu");
    let fake = Box::new(IdleFakeHost { level: AtomicU32::new(0), reads: AtomicU64::new(0) });
    let host_ptr = &*fake as *const IdleFakeHost as *mut c_void;

    {
        let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
        let lens = session.handle();
        session.start_flusher();
        let drainer = LensDrainer::start(Handle(host_ptr), idle_set, idle_read, lens.clone()).unwrap();

        // 1. Lease expired without being dropped cleanly (short TTL, no renewal).
        {
            let lease = LensAskLease::acquire_with_timing(
                &dir,
                AskDepth::Light,
                0,
                150_000_000,
                Duration::from_secs(60),
            )
            .unwrap()
            .unwrap();
            assert_eq!(
                lease.wait_for_activation(&dir, Duration::from_millis(250)),
                HandshakeWait::Acknowledged
            );
            // Wait for TTL expiry while holding the lease (simulating a killed CLI).
            thread::sleep(Duration::from_millis(300));
            assert_idle_cpu_below_one_percent("lease_expired", &fake, &drainer);
            drop(lease);
        }

        // 2. Lease given back cleanly (normal acquire + drop).
        {
            let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
            assert_eq!(
                lease.wait_for_activation(&dir, Duration::from_millis(250)),
                HandshakeWait::Acknowledged
            );
            drop(lease);
            assert_idle_cpu_below_one_percent("lease_given_back", &fake, &drainer);
        }

        // 3. 30 ms lease (acquired and dropped faster than the 100 ms idle poll -> OFF->OFF seq bump).
        {
            let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
            thread::sleep(Duration::from_millis(30));
            drop(lease);
            assert_idle_cpu_below_one_percent("lease_30ms", &fake, &drainer);
        }

        // 4. Two concurrent leases (Light + Deep), both dropped.
        {
            let lease_a = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
            assert_eq!(
                lease_a.wait_for_activation(&dir, Duration::from_millis(250)),
                HandshakeWait::Acknowledged
            );
            let lease_b = LensAskLease::acquire(&dir, AskDepth::Deep, 0).unwrap().unwrap();
            assert_eq!(
                lease_b.wait_for_activation(&dir, Duration::from_millis(250)),
                HandshakeWait::Acknowledged
            );
            drop(lease_a);
            thread::sleep(Duration::from_millis(60));
            assert_eq!(fake.level.load(Ordering::Acquire), KOSM_HOST_LENS_DEEP);
            drop(lease_b);
            assert_idle_cpu_below_one_percent("two_leases", &fake, &drainer);
        }
        drop(drainer);
    }

    // 5. Reopen a brand-new LensSession + LensDrainer on the SAME run directory whose `lens-ask`
    //    already holds an inactive OFF state with seq > 0 (reproduces the ack `both` -> `off` spin).
    {
        let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
        let lens = session.handle();
        session.start_flusher();
        let drainer = LensDrainer::start(Handle(host_ptr), idle_set, idle_read, lens.clone()).unwrap();
        assert_idle_cpu_below_one_percent("reopened_off_nonzero_seq", &fake, &drainer);
        drop(drainer);
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

struct BurstFakeHost {
    level: AtomicU32,
    trigger_seq: AtomicU64,
    lens: LensHandle,
    emitted: AtomicU64,
    max_batches: usize,
    second_batch_delay: Duration,
    queue: Mutex<VecDeque<KosmLensRow>>,
}

unsafe extern "C" fn burst_set(host: *mut c_void, level: u32, _pid: u32) {
    // SAFETY: `host` points to `BurstFakeHost` alive until drainer is dropped.
    let fake = unsafe { &*(host as *const BurstFakeHost) };
    fake.level.store(level, Ordering::Release);
}

unsafe extern "C" fn burst_read(host: *mut c_void, rows: *mut KosmLensRow, most: u32, lost: *mut u64) -> u32 {
    // SAFETY: `host` points to `BurstFakeHost` alive until drainer is dropped.
    let fake = unsafe { &*(host as *const BurstFakeHost) };
    if !lost.is_null() {
        // SAFETY: `lost` is valid writable storage when non-null.
        unsafe { *lost = 0 };
    }
    if fake.lens.current_ask().2 >= fake.trigger_seq.load(Ordering::Acquire) {
        let already = fake.emitted.load(Ordering::Acquire);
        let limit = (fake.max_batches as u64).saturating_mul(u64::from(most));
        if already < limit {
            if already > 0 && !fake.second_batch_delay.is_zero() {
                thread::sleep(fake.second_batch_delay);
            }
            let now = mach_now_ns();
            for i in 0..most {
                let row = KosmLensRow {
                    kind: KOSM_HOST_LENS_COMMIT,
                    pid: 53,
                    commit_no: already + u64::from(i) + 1,
                    t: [now, now, now, now, now + 1_000_000],
                    ..KosmLensRow::default()
                };
                // SAFETY: `i < most` is within caller's `rows` buffer.
                unsafe { rows.add(i as usize).write(row) };
            }
            fake.emitted.fetch_add(u64::from(most), Ordering::AcqRel);
            return most;
        }
    }
    let mut q = fake.queue.lock().unwrap();
    let take = q.len().min(most as usize);
    for i in 0..take {
        let row = q.pop_front().unwrap();
        // SAFETY: `i < most` is within caller's `rows` buffer.
        unsafe { rows.add(i).write(row) };
    }
    take as u32
}

fn count_ring_rows(dir: &std::path::Path) -> usize {
    read_lens_gpu_ring(dir)
        .unwrap()
        .map_or(0, |r| r.records.iter().filter(|rec| matches!(rec.body, GpuRingBody::Row(_))).count())
}

#[test]
fn end_flush_acknowledges_only_after_multi_batch_drain_empties_queue() {
    let dir = temp_dir("burst-ready");
    let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
    let lens = session.handle();
    lens.set_counter_offset(50);
    session.start_flusher();

    let fake = Box::new(BurstFakeHost {
        level: AtomicU32::new(0),
        trigger_seq: AtomicU64::new(u64::MAX),
        lens: lens.clone(),
        emitted: AtomicU64::new(0),
        max_batches: 2, // 2 × 512 = 1,024 rows; batch 2 sleeps 100 ms
        second_batch_delay: Duration::from_millis(100),
        queue: Mutex::new(VecDeque::new()),
    });
    let host_ptr = &*fake as *const BurstFakeHost as *mut c_void;
    let _drainer = LensDrainer::start(Handle(host_ptr), burst_set, burst_read, lens.clone()).unwrap();

    let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(250)), HandshakeWait::Acknowledged);

    // Arm the 1,024-row burst to start when the flush sequence arrives.
    fake.trigger_seq.store(lease.initial_seq() + 1, Ordering::Release);
    let end_mach = mach_now_ns();
    let flush_seq = lease.request_flush().unwrap().unwrap();
    let status = lease.wait_for_end_flush(&dir, flush_seq, end_mach, Duration::from_millis(500));
    assert_eq!(status, HandshakeWait::Acknowledged);
    // All 1,024 rows MUST already be readable in `lens-gpu.bin` at the moment wait_for_end_flush returns.
    assert_eq!(count_ring_rows(&dir), 1024);

    // Also test a simultaneous active-to-active depth switch (Light -> Deep) with 1,024 queued rows.
    fake.emitted.store(0, Ordering::Release);
    let next_seq = flush_seq + 1;
    fake.trigger_seq.store(next_seq, Ordering::Release);
    let deep_lease = LensAskLease::acquire(&dir, AskDepth::Deep, 0).unwrap().unwrap();
    assert_eq!(deep_lease.wait_for_activation(&dir, Duration::from_millis(500)), HandshakeWait::Acknowledged);
    assert_eq!(fake.level.load(Ordering::Acquire), KOSM_HOST_LENS_DEEP);
    assert_eq!(count_ring_rows(&dir), 2048);

    drop(deep_lease);
    drop(lease);
    drop(_drainer);
    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn capped_end_drain_and_write_error_report_incomplete_handshake() {
    let dir = temp_dir("capped-and-err");
    let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
    let lens = session.handle();
    session.start_flusher();

    let fake = Box::new(BurstFakeHost {
        level: AtomicU32::new(0),
        trigger_seq: AtomicU64::new(u64::MAX),
        lens: lens.clone(),
        emitted: AtomicU64::new(0),
        // Exceeds MAX_FINAL_DRAIN_BATCHES (64) so drain_remaining hits its cap without emptying.
        max_batches: MAX_FINAL_DRAIN_BATCHES + 5,
        second_batch_delay: Duration::ZERO,
        queue: Mutex::new(VecDeque::new()),
    });
    let host_ptr = &*fake as *const BurstFakeHost as *mut c_void;
    let _drainer = LensDrainer::start(Handle(host_ptr), burst_set, burst_read, lens.clone()).unwrap();

    let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(250)), HandshakeWait::Acknowledged);

    // 1. Capped drain -> must publish `GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE` and return Incomplete.
    fake.trigger_seq.store(lease.initial_seq() + 1, Ordering::Release);
    let end_mach = mach_now_ns();
    let flush_seq = lease.request_flush().unwrap().unwrap();
    let status = lease.wait_for_end_flush(&dir, flush_seq, end_mach, Duration::from_millis(1000));
    assert_eq!(status, HandshakeWait::Incomplete);
    // Let periodic polling run for 100 ms: it must NOT clear the incomplete flag on its own.
    thread::sleep(Duration::from_millis(100));
    let hdr = read_gpu_ring_header(&dir).unwrap().unwrap();
    assert_ne!(hdr.flags & GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE, 0);

    // 2. Write failure during a multi-batch drain -> must also return Incomplete.
    fake.trigger_seq.store(u64::MAX, Ordering::Release);
    // Clean flush resets `last_clock_write` and clears the incomplete flag.
    let clean_mach = mach_now_ns();
    let clean_seq = lease.request_flush().unwrap().unwrap();
    assert_eq!(
        lease.wait_for_end_flush(&dir, clean_seq, clean_mach, Duration::from_millis(300)),
        HandshakeWait::Acknowledged
    );

    // Arm 1 full batch (512 rows) for `clean_seq + 1` and inject a write failure on batch 0.
    // Because the clean flush just completed, the drainer will not perform a 50 ms clock refresh
    // before the 25 ms flusher picks up `clean_seq + 1`.
    fake.emitted.store((MAX_FINAL_DRAIN_BATCHES + 4) as u64 * DRAIN_BATCH_CAP as u64, Ordering::Release);
    fake.trigger_seq.store(clean_seq + 1, Ordering::Release);
    lens.fail_next_gpu_write_for_test();
    let err_mach = mach_now_ns();
    let err_seq = lease.request_flush().unwrap().unwrap();
    let err_status = lease.wait_for_end_flush(&dir, err_seq, err_mach, Duration::from_millis(500));
    assert_eq!(err_status, HandshakeWait::Incomplete);

    drop(lease);
    drop(_drainer);
    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn in_flight_poll_never_acknowledges_before_post_request_drain_empties_queue() {
    struct InFlightHost {
        arm_stall: AtomicBool,
        stalled_in_poll: AtomicBool,
        release_poll: AtomicBool,
        post_request_emitted: AtomicBool,
        post_request_ready: AtomicBool,
    }

    unsafe extern "C" fn set_fn(_: *mut c_void, _: u32, _: u32) {}

    unsafe extern "C" fn read_fn(
        host: *mut c_void,
        rows: *mut KosmLensRow,
        most: u32,
        lost: *mut u64,
    ) -> u32 {
        // SAFETY: `host` points to `InFlightHost` alive until drainer is dropped.
        let fake = unsafe { &*(host as *const InFlightHost) };
        if !lost.is_null() {
            // SAFETY: `lost` is valid writable storage.
            unsafe { *lost = 0 };
        }
        if fake.arm_stall.load(Ordering::Acquire) && !fake.stalled_in_poll.swap(true, Ordering::AcqRel) {
            // Stall inside a periodic active poll while the test fires `request_flush()`.
            while !fake.release_poll.load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(2));
            }
            let now = mach_now_ns();
            // SAFETY: `most >= 1` for DRAIN_BATCH_CAP.
            unsafe {
                rows.write(KosmLensRow {
                    kind: KOSM_HOST_LENS_COMMIT,
                    pid: 88,
                    commit_no: 1,
                    t: [now, now, now, now, now + 1000],
                    ..KosmLensRow::default()
                });
            }
            return 1;
        }
        if fake.post_request_ready.load(Ordering::Acquire)
            && !fake.post_request_emitted.swap(true, Ordering::AcqRel)
        {
            let now = mach_now_ns();
            let take = 10u32.min(most);
            for i in 0..take {
                // SAFETY: `i < most` is within caller buffer.
                unsafe {
                    rows.add(i as usize).write(KosmLensRow {
                        kind: KOSM_HOST_LENS_COMMIT,
                        pid: 88,
                        commit_no: 2 + u64::from(i),
                        t: [now, now, now, now, now + 1000],
                        ..KosmLensRow::default()
                    });
                }
            }
            return take;
        }
        0
    }

    let dir = temp_dir("in-flight-drain");
    let mut session = LensSession::open_for_run(&dir, "vm", false).unwrap();
    let lens = session.handle();
    session.start_flusher();

    let fake = Box::new(InFlightHost {
        arm_stall: AtomicBool::new(false),
        stalled_in_poll: AtomicBool::new(false),
        release_poll: AtomicBool::new(false),
        post_request_emitted: AtomicBool::new(false),
        post_request_ready: AtomicBool::new(false),
    });
    let host_ptr = &*fake as *const InFlightHost as *mut c_void;
    let _drainer = LensDrainer::start(Handle(host_ptr), set_fn, read_fn, lens.clone()).unwrap();

    let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(300)), HandshakeWait::Acknowledged);

    // Arm the next periodic poll to stall mid-read.
    fake.arm_stall.store(true, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(1);
    while !fake.stalled_in_poll.load(Ordering::Acquire) {
        assert!(Instant::now() < deadline, "drainer never entered periodic poll");
        thread::sleep(Duration::from_millis(2));
    }

    // While the periodic poll is blocked mid-read, fire `request_flush()`, wait 40 ms so the
    // flusher observes `flush_seq`, then release the stalled poll and make 10 post-request rows ready.
    let end_mach = mach_now_ns();
    let flush_seq = lease.request_flush().unwrap().unwrap();
    thread::sleep(Duration::from_millis(40));
    fake.post_request_ready.store(true, Ordering::Release);
    fake.release_poll.store(true, Ordering::Release);

    // End flush must wait for a fresh post-request drain to collect all 10 post-request rows + 1 in-flight row.
    assert_eq!(
        lease.wait_for_end_flush(&dir, flush_seq, end_mach, Duration::from_millis(500)),
        HandshakeWait::Acknowledged
    );
    assert_eq!(count_ring_rows(&dir), 11);

    drop(lease);
    drop(_drainer);
    drop(session);
    std::fs::remove_dir_all(&dir).unwrap();
}

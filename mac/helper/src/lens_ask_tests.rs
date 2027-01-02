// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::atomic::{AtomicBool, Ordering};

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("gh-lens-ask-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn concurrent_leases_do_not_disable_each_other_and_killed_lease_expires() {
    let dir = temp_dir("concurrent");
    let host = LensAskHost::open(&dir, false).unwrap();
    let mode = fs::metadata(dir.join(LENS_ASK_FILE)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(host.poll().depth, AskDepth::Off);
    assert!(!host.poll().wants_events());

    let lease_a = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
    assert_eq!(host.poll().depth, AskDepth::Light);
    assert_eq!(host.poll().active_leases, 1);

    let lease_b = LensAskLease::acquire(&dir, AskDepth::Deep, 42).unwrap().unwrap();
    let sum = host.poll();
    assert_eq!((sum.depth, sum.pid, sum.active_leases), (AskDepth::Deep, 42, 2));

    // Dropping A keeps B active.
    drop(lease_a);
    let sum = host.poll();
    assert_eq!((sum.depth, sum.pid, sum.active_leases), (AskDepth::Deep, 42, 1));

    // Dropping B returns host to Off.
    drop(lease_b);
    let sum = host.poll();
    assert_eq!((sum.depth, sum.active_leases), (AskDepth::Off, 0));

    // Simulate a killed CLI: write a short-lived slot directly without dropping cleanly.
    let file = open_existing_safe(&dir.join(LENS_ASK_FILE), true).unwrap().unwrap();
    assert!(matches!(
        upsert_lease_file(&file, 9999, AskDepth::Light, 0, 123, 80_000_000).unwrap(),
        UpsertOutcome::Acquired { .. }
    ));
    assert_eq!(host.poll().depth, AskDepth::Light);
    thread::sleep(Duration::from_millis(110));
    assert_eq!(host.poll().depth, AskDepth::Off);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn older_helper_without_lens_ask_is_not_created_and_symlinks_are_refused() {
    let dir = temp_dir("compat");
    assert!(LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().is_none());
    assert!(!dir.join(LENS_ASK_FILE).exists());
    assert_eq!(inspect_lens_ask(&dir), Ok(None));

    let target = dir.join("outside");
    fs::write(&target, b"keep").unwrap();
    symlink(&target, dir.join(LENS_ASK_FILE)).unwrap();
    assert!(LensAskHost::open(&dir, false).is_err());
    assert!(LensAskLease::acquire(&dir, AskDepth::Light, 0).is_err());
    assert_eq!(fs::read(&target).unwrap(), b"keep");

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn gpu_ring_writer_wraps_resumes_epoch_and_rejects_torn_or_cutoff_records() {
    let dir = temp_dir("gpu-ring");
    let mut writer = LensGpuWriter::open_with_capacity(&dir, 8).unwrap();
    assert_eq!(writer.helper_epoch(), 1);
    let clock = ClockLine {
        mach_ns: 1_000_000,
        wall_ns: 2_000_000,
        counter_offset: -42,
        lost_total: 3,
        helper_pid: std::process::id(),
        timebase_numer: 125,
        timebase_denom: 3,
        depth: 1,
        flags: guesthouse_lens_l0::CLOCK_FLAG_HAS_COUNTER_OFFSET,
    };
    let rows: Vec<KosmLensRow> =
        (1..=10).map(|i| KosmLensRow { kind: 1, pid: 77, commit_no: i, ..KosmLensRow::default() }).collect();
    // Write 3 batches so the 8-slot ring wraps around cleanly.
    writer.write_batch(clock, &rows[0..3]).unwrap(); // seq 1..=4
    writer.write_batch(clock, &rows[3..7]).unwrap(); // seq 5..=9 (wraps slot 0)
    drop(writer);

    // Resume helper: bumps epoch to 2 and preserves previous rows in ring.
    let mut resumed = LensGpuWriter::open_with_capacity(&dir, 8).unwrap();
    assert_eq!(resumed.helper_epoch(), 2);
    resumed.write_batch(clock, &rows[7..9]).unwrap(); // seq 10..=12
    drop(resumed);

    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    assert_eq!(parsed.header.write_seq, 12);
    assert_eq!(parsed.header.helper_epoch, 2);
    assert_eq!(parsed.records.len(), 8);
    assert_eq!(parsed.records.first().unwrap().seq, 5);
    assert_eq!(parsed.records.last().unwrap().seq, 12);
    assert_eq!(parsed.records.first().unwrap().helper_epoch, 1);
    assert_eq!(parsed.records.last().unwrap().helper_epoch, 2);
    assert_eq!(parsed.ring_overwritten, 4);
    assert_eq!(parsed.torn_slots, 0);

    // Corrupt one slot mid-record (torn write) and cut off trailing bytes.
    let path = dir.join(LENS_GPU_FILE);
    let mut raw = fs::read(&path).unwrap();
    raw[LENS_GPU_RECORD_BYTES + 20] ^= 0xff; // slot 0 (seq 9) corrupted
    raw.truncate(raw.len() - 40); // cut off last slot (slot 7 -> partial)
    fs::write(&path, &raw).unwrap();
    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    assert_eq!(parsed.torn_slots, 1);
    assert_eq!(parsed.in_ring_missing, 2);
    assert_eq!(parsed.truncated_tail_bytes, LENS_GPU_RECORD_BYTES - 40);
    assert_eq!(parsed.records.len(), 6);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn handshake_skips_wait_without_kosm_and_writer_tracks_overflow_and_full_ask_table() {
    let dir = temp_dir("handshake-and-loss");
    let _host = LensAskHost::open(&dir, false).unwrap();

    // No lens-gpu.bin -> wait_for_activation returns Skipped immediately (0 ms wait).
    let lease = LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap();
    assert!(!lease.always_on());
    let t0 = Instant::now();
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(200)), HandshakeWait::Skipped);
    assert!(t0.elapsed() < Duration::from_millis(50));

    // lens-gpu.bin present WITHOUT GPU_HDR_FLAG_KOSM_READY -> still skips wait immediately.
    let mut writer = LensGpuWriter::open_with_capacity(&dir, 4).unwrap();
    let t1 = Instant::now();
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(200)), HandshakeWait::Skipped);
    assert!(t1.elapsed() < Duration::from_millis(50));

    // Once Kosmodrom marks ready and acknowledges `initial_seq`, handshake succeeds.
    writer.set_kosm_ready(true).unwrap();
    let clock = ClockLine {
        mach_ns: 5_000,
        wall_ns: 9_000,
        counter_offset: 0,
        lost_total: 0,
        helper_pid: std::process::id(),
        timebase_numer: 125,
        timebase_denom: 3,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: 0,
    };
    // Writing 6 rows into a 4-slot ring drops 3 rows from the batch, records them in lost_total,
    // and marks that ack incomplete so a caller never mistakes an overflowed flush for complete.
    let rows = vec![KosmLensRow { kind: 1, pid: 1, ..KosmLensRow::default() }; 6];
    writer.write_batch_with_ack(clock, &rows, lease.initial_seq()).unwrap();
    assert_eq!(writer.writer_lost(), 3);
    assert_eq!(lease.wait_for_activation(&dir, Duration::from_millis(200)), HandshakeWait::Incomplete);

    // Subsequent clean flush with a higher sequence clears the incomplete flag.
    let flush_seq = lease.request_flush().unwrap().unwrap();
    let mut end_clock = clock;
    end_clock.mach_ns = 9_000;
    writer.write_batch_with_ack(end_clock, &[], flush_seq).unwrap();
    assert_eq!(
        lease.wait_for_end_flush(&dir, flush_seq, 9_000, Duration::from_millis(200)),
        HandshakeWait::Acknowledged
    );

    // An explicitly flagged incomplete flush is NOT cleared by periodic ack_ask_seq == 0 writes.
    let flush_seq2 = lease.request_flush().unwrap().unwrap();
    end_clock.mach_ns = 12_000;
    writer.write_batch_with_status(end_clock, &[], flush_seq2, true).unwrap();
    end_clock.mach_ns = 13_000;
    writer.write_batch(end_clock, &[]).unwrap();
    assert_eq!(
        lease.wait_for_end_flush(&dir, flush_seq2, 12_000, Duration::from_millis(200)),
        HandshakeWait::Incomplete
    );
    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    assert_eq!(parsed.header.lost_total, 3);
    assert_ne!(parsed.header.flags & GPU_HDR_FLAG_LAST_DRAIN_INCOMPLETE, 0);

    // Filling all 16 lease slots causes the 17th acquire to return Err(WouldBlock) (not silent None).
    let mut extra = Vec::new();
    for _ in 0..15 {
        extra.push(LensAskLease::acquire(&dir, AskDepth::Light, 0).unwrap().unwrap());
    }
    let err = LensAskLease::acquire(&dir, AskDepth::Light, 0).err().expect("full table must error");
    assert_eq!(err.kind(), ErrorKind::WouldBlock);
    drop(extra);
    drop(lease);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn write_error_propagates_dropped_rows_into_subsequent_lost_total() {
    let dir = temp_dir("write-err-loss");
    let mut writer = LensGpuWriter::open_with_capacity(&dir, 8).unwrap();
    let clock = ClockLine {
        mach_ns: 1_000,
        wall_ns: 2_000,
        counter_offset: 0,
        lost_total: 0,
        helper_pid: std::process::id(),
        timebase_numer: 125,
        timebase_denom: 3,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: 0,
    };
    let rows = vec![KosmLensRow { kind: 1, pid: 10, commit_no: 1, ..KosmLensRow::default() }; 2];
    writer.write_batch(clock, &rows[..1]).unwrap();

    // Swap in a read-only handle temporarily to simulate an EBADF/ENOSPC/EFBIG pwrite failure.
    let ro = File::open(dir.join(LENS_GPU_FILE)).unwrap();
    let rw = std::mem::replace(&mut writer.file, ro);
    assert!(writer.write_batch(clock, &rows).is_err());
    assert_eq!(writer.writer_lost(), 2);

    // Restore writable handle; the next successful batch must report the 2 lost rows in lost_total.
    writer.file = rw;
    writer.write_batch(clock, &rows[..1]).unwrap();
    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    assert_eq!(parsed.header.lost_total, 2);
    let last_clock = parsed
        .records
        .iter()
        .rev()
        .find_map(|r| match r.body {
            guesthouse_lens_l0::GpuRingBody::Clock(c) => Some(c),
            guesthouse_lens_l0::GpuRingBody::Row(_) => None,
        })
        .expect("clock record");
    assert_eq!(last_clock.lost_total, 2);

    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn concurrent_ring_snapshots_never_expose_unpublished_slots_or_bad_checksum() {
    let dir = temp_dir("concurrent-ring");
    let mut writer = LensGpuWriter::open_with_capacity(&dir, 64).unwrap();
    let clock = ClockLine {
        mach_ns: 10_000,
        wall_ns: 20_000,
        counter_offset: 0,
        lost_total: 0,
        helper_pid: std::process::id(),
        timebase_numer: 125,
        timebase_denom: 3,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: 0,
    };
    writer.write_batch(clock, &[]).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_w = Arc::clone(&stop);
    let writer_thread = thread::spawn(move || {
        let mut commit_no = 1u64;
        while !stop_w.load(Ordering::Relaxed) {
            let batch: Vec<KosmLensRow> = (0..4)
                .map(|_| {
                    let row = KosmLensRow { kind: 1, pid: 10, commit_no, ..KosmLensRow::default() };
                    commit_no += 1;
                    row
                })
                .collect();
            let mut c = clock;
            c.mach_ns = 10_000 + commit_no * 1_000;
            writer.write_batch(c, &batch).unwrap();
        }
    });

    for _ in 0..250 {
        let parsed = read_lens_gpu_ring(&dir)
            .expect("snapshot must not fail with BadChecksum")
            .expect("ring must exist");
        let first_expected = parsed.header.write_seq.saturating_sub(parsed.header.capacity).saturating_add(1);
        for rec in &parsed.records {
            assert!(
                rec.seq >= first_expected && rec.seq <= parsed.header.write_seq,
                "record seq {} outside published window [{}, {}]",
                rec.seq,
                first_expected,
                parsed.header.write_seq
            );
        }
        for pair in parsed.records.windows(2) {
            assert!(pair[0].seq < pair[1].seq);
        }
    }

    stop.store(true, Ordering::Relaxed);
    writer_thread.join().unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn default_64mib_ring_stays_sparse_and_full_read_fits_within_budget() {
    use std::os::unix::fs::MetadataExt;

    assert_eq!(LENS_GPU_DEFAULT_CAPACITY, 524_288);
    assert_eq!(LENS_GPU_MAX_CAPACITY, 1_048_576);

    let dir = temp_dir("sparse-64mib");
    let mut writer = LensGpuWriter::open(&dir).unwrap();
    let clock = ClockLine {
        mach_ns: 1_000_000,
        wall_ns: 2_000_000,
        counter_offset: 0,
        lost_total: 0,
        helper_pid: std::process::id(),
        timebase_numer: 125,
        timebase_denom: 3,
        depth: KOSM_HOST_LENS_LIGHT,
        flags: 0,
    };
    let small_rows = vec![KosmLensRow { kind: 1, pid: 7, commit_no: 1, ..KosmLensRow::default() }; 8];
    writer.write_batch(clock, &small_rows).unwrap();
    let meta = fs::metadata(dir.join(LENS_GPU_FILE)).unwrap();
    // Sparse file grows only with written slots (logical & allocated size both far below 64 MiB).
    assert!(meta.len() < 64 * 1024, "small run logical len {} should not preallocate 64 MiB", meta.len());
    assert!(
        meta.blocks().saturating_mul(512) < 1024 * 1024,
        "small run allocated bytes {} should stay sparse",
        meta.blocks().saturating_mul(512)
    );

    // Fill the entire 524,288-slot (64 MiB) ring plus a small wrap-around and measure snapshot read + parse.
    let batch: Vec<KosmLensRow> =
        (0..4095).map(|i| KosmLensRow { kind: 1, pid: 7, commit_no: i, ..KosmLensRow::default() }).collect();
    // 128 batches × (4095 rows + 1 clock) = 524,288 records, plus 9 earlier = 524,297 total (wraps 9).
    for b in 0..128u64 {
        let mut c = clock;
        c.mach_ns = 1_000_000 + (b + 1) * 10_000_000;
        writer.write_batch(c, &batch).unwrap();
    }
    drop(writer);

    let t0 = Instant::now();
    let parsed = read_lens_gpu_ring(&dir).unwrap().unwrap();
    let elapsed = t0.elapsed();
    eprintln!("full 64 MiB (524,288 rows) read+parse: {:.1} ms", elapsed.as_secs_f64() * 1000.0);
    assert_eq!(parsed.header.capacity, LENS_GPU_DEFAULT_CAPACITY);
    assert_eq!(parsed.header.write_seq, 9 + 128 * 4096);
    assert_eq!(parsed.records.len(), LENS_GPU_DEFAULT_CAPACITY as usize);
    assert_eq!(parsed.ring_overwritten, 9);
    assert_eq!(parsed.in_ring_missing, 0);
    assert_eq!(parsed.torn_slots, 0);
    // In release builds (used by the shipping CLI) reading + parsing all 64 MiB must stay well under 300 ms.
    if !cfg!(debug_assertions) {
        assert!(elapsed < Duration::from_millis(300), "full 64 MiB read+parse took {elapsed:?} (>= 300 ms)");
    }

    fs::remove_dir_all(&dir).unwrap();
}

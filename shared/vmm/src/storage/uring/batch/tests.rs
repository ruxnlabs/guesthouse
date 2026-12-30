// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
use super::*;
use crate::layout::RAM_BASE;
use crate::mem::GuestMemory;
use crate::storage::write_errors::DiskErrors;
use crate::virtio::blk::pool::WriteBarrier;
use std::cell::RefCell;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

const PAGE: usize = 4096;

fn memory() -> Arc<GuestMemory> {
    Arc::new(GuestMemory::new_shm(RAM_BASE, PAGE * DEPTH).unwrap())
}

fn send(
    batch: &mut Batch<'_, usize>,
    mem: &Arc<GuestMemory>,
    barrier: &Arc<WriteBarrier>,
    tag: usize,
    bytes: usize,
    write: bool,
    done: &impl Fn(Done<usize>),
) {
    let dma = mem.begin_owned_dma();
    let at = (tag % DEPTH * bytes) as u64;
    let (ptr, len) = mem.resolve_slices(RAM_BASE + at, bytes).unwrap();
    let src = [(ptr.cast_const(), len)];
    let dst = [(ptr, len)];
    let spans = if write {
        Spans::Write { src: &src, ticket: barrier.begin_write(), flush: false }
    } else {
        Spans::Read(&dst)
    };
    // SAFETY: the test image and the guarded mapping each cover this range.
    unsafe { batch.push(tag, dma, at, bytes, spans, done) };
}

fn image(file: File, ring: IoUring) -> IoUringBlockBackend {
    IoUringBlockBackend::with_single_ring(file, "raw".into(), BlockFlushMode::Barrier, false, false, ring)
        .unwrap()
}

#[test]
fn a_write_keeps_its_range_until_the_ring_consumes_its_result() {
    let Some(inner) = IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let disk = DiskErrors::for_machine(true).watch(0, inner);
    let locks = disk.raw_image().unwrap().watched.unwrap().ranges().unwrap();
    let mem = memory();
    let barrier = Arc::new(WriteBarrier::new());
    let mut batch = Batch::new(disk.as_ref(), &RingKick::default(), &|| {}).unwrap();
    send(&mut batch, &mem, &barrier, 0, PAGE, true, &|_| panic!("early completion"));
    assert_eq!(batch.enter(), 1);
    batch.staged.clear();
    // Another queue must not overwrite data we may still need to retry.
    assert!(locks.try_hold(512, 8192).is_none());
    assert!(locks.try_hold(4096, 8192).is_some());
    batch.drain(&|c| assert!(c.ok));
    assert!(locks.try_hold(512, 8192).is_some());
}

#[test]
fn a_reused_write_buffer_never_overwrites_the_next_sector() {
    let Some(inner) = IoUringBlockBackend::for_queue_test() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    // Disk-full retries require a private copy even for the larger write.
    let disk = DiskErrors::for_machine(true).watch(0, inner.clone());
    let mem = memory();
    let barrier = Arc::new(WriteBarrier::new());
    let done = |c: Done<usize>| assert!(c.ok);
    for prefix in [0, 512] {
        let mut batch = Batch::new(disk.as_ref(), &RingKick::default(), &|| {}).unwrap();
        let slot = *batch.free.last().unwrap();
        for bytes in [PAGE, 2 * PAGE, PAGE] {
            inner.file.write_all_at(&[0x76; 3 * PAGE], 0).unwrap();
            mem.write_bytes(RAM_BASE, &[0x35; 2 * PAGE]).unwrap();
            send(&mut batch, &mem, &barrier, 0, bytes, true, &done);
            assert_eq!(batch.staged, [slot]);
            if prefix == 0 {
                batch.drain(&done);
            } else {
                // Simulate a short CQE. The marker also detects replay of the first sector.
                batch.staged.clear();
                batch.complete(slot, Some(prefix as i32), &done);
            }
            let mut got = [0; 3 * PAGE];
            inner.file.read_exact_at(&mut got, 0).unwrap();
            assert!(got[..prefix].iter().all(|&b| b == 0x76));
            assert!(got[prefix..bytes].iter().all(|&b| b == 0x35));
            assert!(got[bytes..].iter().all(|&b| b == 0x76));
        }
    }
}

#[test]
fn a_ready_group_of_write_through_commands_shares_one_sync_before_completion() {
    for (lost, reads) in [(false, 0), (true, 0), (false, 2), (true, 2)] {
        let Some(disk) = IoUringBlockBackend::for_queue_test() else {
            return crate::skipped::skipped("io_uring is unavailable");
        };
        disk.flush_lock.lock().unwrap().lost = lost;
        let mem = memory();
        let barrier = Arc::new(WriteBarrier::new());
        let completed = RefCell::new(Vec::new());
        let notices = RefCell::new(Vec::new());
        let notify = || {
            notices.borrow_mut().push((completed.borrow().len(), disk.sync_calls.load(Ordering::Acquire)));
        };
        let mut batch = Batch::new(disk.as_ref(), &RingKick::default(), &notify).unwrap();
        let done = |c: Done<usize>| {
            assert_eq!(c.ok, !c.write || !lost);
            assert_eq!(disk.sync_calls.load(Ordering::Acquire), u64::from(c.write));
            completed.borrow_mut().push(c.tag);
        };
        for i in 0..reads {
            send(&mut batch, &mem, &barrier, i, PAGE, false, &done);
        }
        for i in reads..DEPTH {
            let dma = mem.begin_owned_dma();
            let offset = (i * PAGE) as u64;
            let (p, len) = mem.resolve_slices(RAM_BASE + offset, PAGE).unwrap();
            let src = [(p.cast_const(), len)];
            let spans = Spans::Write { src: &src, ticket: barrier.begin_write(), flush: true };
            // SAFETY: this page belongs to the guarded mapping and fits in the image.
            unsafe { batch.push(i, dma, offset, len, spans, &done) };
        }
        // Force one snapshot independently of kernel timing.
        batch.broken = true;
        batch.submit(&done);
        assert_eq!(*completed.borrow(), (0..DEPTH).collect::<Vec<_>>());
        if reads == 0 {
            assert_eq!(*notices.borrow(), [(DEPTH, 1)]);
        } else {
            assert_eq!(*notices.borrow(), [(reads, 0), (DEPTH, 1)]);
        }
        assert_eq!(disk.flush().is_err(), lost);
        assert_eq!(disk.sync_calls.load(Ordering::Acquire), 1);
    }
}

#[test]
fn a_full_queue_drains_and_each_command_completes_once() {
    let Some(ring) = try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let file = tempfile::tempfile().unwrap();
    file.set_len((DEPTH * PAGE) as u64).unwrap();
    let disk = image(file, ring);
    let mem = memory();
    let barrier = Arc::new(WriteBarrier::new());
    let mut batch = Batch::new(&disk, &RingKick::default(), &|| {}).unwrap();
    assert!(Batch::<usize>::new(&disk, &RingKick::default(), &|| {}).is_none());
    let tags = RefCell::new(Vec::new());
    let done = |c: Done<usize>| {
        assert!(c.ok);
        tags.borrow_mut().push(c.tag);
    };
    for i in 0..DEPTH * 3 + 1 {
        send(&mut batch, &mem, &barrier, i, PAGE, true, &done);
    }
    batch.drain(&done);
    assert!(batch.idle());
    drop(batch);
    assert_eq!(disk.live_rings(), 1);
    let mut tags = tags.into_inner();
    tags.sort_unstable();
    assert_eq!(tags, (0..DEPTH * 3 + 1).collect::<Vec<_>>());
    barrier.wait_until_drained(barrier.snapshot_seq());
    disk.flush().unwrap();
    assert_eq!(disk.sync_calls.load(Ordering::Acquire), 1);
}

#[test]
fn failed_enter_does_not_replay_stale_writes_on_the_next_checkout() {
    let Some(_probe) = try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let ring = IoUring::builder().setup_r_disabled().build(RING_ENTRIES).unwrap();
    let file = tempfile::tempfile().unwrap();
    file.set_len((DEPTH * PAGE) as u64).unwrap();
    let disk = image(file, ring);
    let mem = memory();
    let barrier = Arc::new(WriteBarrier::new());
    let mut batch = Batch::new(&disk, &RingKick::default(), &|| {}).unwrap();
    for i in 0..3 {
        mem.write_bytes(RAM_BASE + (i * PAGE) as u64, &[i as u8 + 1; PAGE]).unwrap();
        send(&mut batch, &mem, &barrier, i, PAGE, true, &|_| panic!("early completion"));
    }
    // The fallback must use each slot's original data even if the guest changes it.
    mem.write_bytes(RAM_BASE, &[0; 3 * PAGE]).unwrap();
    batch.drain(&|c| assert!(c.ok));
    assert!(!batch.accepts(1));
    drop(batch);
    assert_eq!(disk.live_rings(), 0);
    for i in 0..3 {
        let mut bytes = [0; PAGE];
        disk.file.read_exact_at(&mut bytes, (i * PAGE) as u64).unwrap();
        assert_eq!(bytes, [i as u8 + 1; PAGE]);
    }
    disk.flush().unwrap();
}

#[test]
fn a_write_fault_in_the_middle_does_not_lose_either_read_or_its_error_record() {
    let Some(ring) = try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let image_file = tempfile::NamedTempFile::new().unwrap();
    image_file.as_file().set_len((PAGE * DEPTH) as u64).unwrap();
    // Advertise a writable image, but have the kernel refuse the write.
    let disk = image(File::open(image_file.path()).unwrap(), ring);
    let errors = DiskErrors::default();
    let disk = errors.watch(3, Arc::new(disk));
    let mem = memory();
    let barrier = Arc::new(WriteBarrier::new());
    let mut batch = Batch::new(disk.as_ref(), &RingKick::default(), &|| {}).unwrap();
    let results = RefCell::new(Vec::new());
    let done = |c: Done<usize>| results.borrow_mut().push((c.tag, c.ok));
    for i in 0..3 {
        send(&mut batch, &mem, &barrier, i, PAGE, i == 1, &done);
    }
    batch.drain(&done);
    let mut results = results.into_inner();
    results.sort_unstable();
    assert_eq!(results, [(0, true), (1, false), (2, true)]);
    assert_eq!(errors.snapshot().len(), 1);
}

#[test]
fn a_short_write_advances_across_vectors_and_retry_never_touches_the_prefix() {
    let file = tempfile::tempfile().unwrap();
    let mut bytes = [5u8; 12];
    let mut slot = Slot::<()> {
        request: None,
        iovs: bytes
            .chunks_mut(4)
            .map(|p| libc::iovec { iov_base: p.as_mut_ptr().cast(), iov_len: p.len() })
            .collect(),
        offset: 2,
        first: 0,
        copy: Vec::new(),
    };
    let fd = file.as_raw_fd();
    for rc in [6, -libc::EINTR, -libc::EAGAIN] {
        file.write_all_at(&[9; 14], 0).unwrap();
        slot.offset = 2;
        slot.first = 0;
        slot.iovs = bytes
            .chunks_mut(4)
            .map(|p| libc::iovec { iov_base: p.as_mut_ptr().cast(), iov_len: p.len() })
            .collect();
        slot.finish(fd, true, Some(rc)).unwrap();
        let mut got = [0; 14];
        file.read_exact_at(&mut got, 0).unwrap();
        let split = 2 + rc.max(0) as usize;
        assert!(got[..split].iter().all(|&b| b == 9));
        assert!(got[split..].iter().all(|&b| b == 5));
    }
    assert_eq!(slot.finish(fd, true, Some(0)).unwrap_err().kind(), io::ErrorKind::WriteZero);
    assert_eq!(slot.finish(fd, false, Some(0)).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
}

#[test]
fn leaving_after_enter_waits_for_kernel_ownership_to_end_before_releasing_dma() {
    // Exercise direct DMA from the guest, beyond the small-write copy.
    const SIZE: usize = 2 * PAGE;
    let Some(ring) = try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let file = tempfile::tempfile().unwrap();
    file.set_len((DEPTH * SIZE) as u64).unwrap();
    let disk = image(file, ring);
    let mem = Arc::new(GuestMemory::new_shm(RAM_BASE, DEPTH * SIZE).unwrap());
    let barrier = Arc::new(WriteBarrier::new());
    let mut batch = Batch::new(&disk, &RingKick::default(), &|| {}).unwrap();
    for i in 0..DEPTH {
        mem.write_bytes(RAM_BASE + (i * SIZE) as u64, &[0xab; SIZE]).unwrap();
        send(&mut batch, &mem, &barrier, i, SIZE, true, &|_| panic!("early completion"));
    }
    assert_eq!(batch.enter(), DEPTH);
    assert_eq!(Arc::strong_count(&mem), DEPTH + 1);
    drop(batch);
    assert_eq!(Arc::strong_count(&mem), 1);
    barrier.wait_until_drained(barrier.snapshot_seq());
    disk.flush().unwrap();
    let mut data = vec![0; DEPTH * SIZE];
    disk.file.read_exact_at(&mut data, 0).unwrap();
    assert!(data.iter().all(|&b| b == 0xab));
}

#[test]
#[ignore = "set GH_TEST_TMPFS to a private 1 MiB tmpfs"]
fn one_continue_releases_all_full_writes_and_never_replays_a_written_prefix() {
    use crate::storage::held_disk::until;
    use std::fs;
    use std::thread;

    let Some(ring) = try_setup().unwrap() else {
        return crate::skipped::skipped("io_uring is unavailable");
    };
    let dir = tempfile::tempdir_in(std::env::var_os("GH_TEST_TMPFS").unwrap()).unwrap();
    let file = tempfile::tempfile_in(dir.path()).unwrap();
    file.set_len((DEPTH * PAGE) as u64).unwrap();
    let view = file.try_clone().unwrap();
    let filler = dir.path().join("filler");
    fs::write(&filler, vec![1; (1 << 20) - PAGE]).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(0, Arc::new(image(file, ring)));
    let space = errors.space.as_ref().unwrap();
    let _hold = space.watch(|| true).unwrap();
    let barrier = Arc::new(WriteBarrier::new());
    let mem = memory();
    mem.write_bytes(RAM_BASE, &[0x35; PAGE * 4]).unwrap();
    thread::scope(|s| {
        let writer = s.spawn(|| {
            let mut batch = Batch::new(disk.as_ref(), &RingKick::default(), &|| {}).unwrap();
            let done = |c: Done<usize>| assert!(c.ok);
            for i in [0, 2] {
                let dma = mem.begin_owned_dma();
                let offset = (i * PAGE) as u64;
                let (p, len) = mem.resolve_slices(RAM_BASE + offset, 2 * PAGE).unwrap();
                let src = [(p.cast_const(), len)];
                let spans = Spans::Write { src: &src, ticket: barrier.begin_write(), flush: false };
                // SAFETY: both pages are guarded and inside the image.
                unsafe { batch.push(i, dma, offset, len, spans, &done) };
            }
            batch.drain(&done);
        });
        until("disk full", || space.parked() || writer.is_finished());
        assert!(space.parked());
        let target = barrier.snapshot_seq();
        let (order, backend) = (&barrier, &disk);
        let flush = s.spawn(move || {
            order.wait_until_drained(target);
            backend.flush().unwrap();
        });
        assert!(!flush.is_finished());
        mem.write_bytes(RAM_BASE, &[0xcc; PAGE * 4]).unwrap();
        assert!(space.continue_with(false, || panic!("still full"), || ()).is_err());
        let mut got = [0; PAGE * 4];
        view.read_exact_at(&mut got, 0).unwrap();
        let written = got.as_chunks::<PAGE>().0.iter().position(|p| p[0] == 0x35).unwrap();
        // An observable marker makes a duplicate write fail this test.
        view.write_all_at(&[0x76; PAGE], (written * PAGE) as u64).unwrap();
        fs::remove_file(filler).unwrap();
        space
            .continue_with(
                false,
                || {
                    writer.join().unwrap();
                    flush.join().unwrap();
                    Ok(())
                },
                || (),
            )
            .unwrap();
        view.read_exact_at(&mut got, 0).unwrap();
        for (i, page) in got.as_chunks::<PAGE>().0.iter().enumerate() {
            assert_eq!(page, &[if i == written { 0x76 } else { 0x35 }; PAGE]);
        }
    });
    assert!(errors.snapshot().is_empty());
}

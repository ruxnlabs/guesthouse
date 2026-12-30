// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Stand in for a disk that accepts a prefix before running out of space.

use super::*;
use crate::storage::held_disk::until;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

#[derive(Default)]
pub(crate) struct ShortDisk {
    raw: bool,
    full_on_flush: bool,
    room: AtomicBool,
    writes: AtomicUsize,
    flushes: AtomicUsize,
    data: Mutex<Vec<u8>>,
}

impl BlockBackend for ShortDisk {
    fn raw_image(&self) -> Option<crate::storage::RawImage<'_>> {
        self.raw.then(crate::storage::RawImage::file)
    }

    fn capacity_bytes(&self) -> u64 {
        4 << 20
    }
    fn logical_block_size(&self) -> u32 {
        512
    }
    fn physical_block_size(&self) -> u32 {
        4096
    }
    fn discard_granularity(&self) -> u32 {
        4096
    }
    fn writeback(&self) -> bool {
        true
    }
    fn read_only(&self) -> bool {
        false
    }
    fn serial(&self) -> &str {
        "data"
    }
    unsafe fn readv(&self, _: u64, _: &mut [(*mut u8, usize)]) -> io::Result<()> {
        unreachable!()
    }
    unsafe fn writev(&self, offset: u64, slices: &[(*const u8, usize)]) -> io::Result<()> {
        let room = self.room.load(Ordering::Acquire);
        let mut data = self.data.lock().unwrap();
        data.resize(self.capacity_bytes() as usize, 0);
        let mut at = offset as usize;
        for &(ptr, len) in slices {
            let count = if room { len } else { len / 2 };
            // SAFETY: the caller keeps the span readable and count is at most its length.
            unsafe { crate::mem::volatile_copy_from_guest(ptr, &mut data[at..at + count]) };
            at += count;
            if !room {
                break;
            }
        }
        self.writes.fetch_add(1, Ordering::Release);
        if room { Ok(()) } else { Err(io::Error::from_raw_os_error(libc::ENOSPC)) }
    }
    fn flush(&self) -> io::Result<()> {
        self.flushes.fetch_add(1, Ordering::Release);
        if self.full_on_flush { Err(io::Error::from_raw_os_error(libc::ENOSPC)) } else { Ok(()) }
    }
    fn discard(&self, _: u64, _: u64) -> io::Result<()> {
        self.write_zeroes(0, 0, true)
    }
    fn write_zeroes(&self, _: u64, _: u64, _: bool) -> io::Result<()> {
        self.writes.fetch_add(1, Ordering::Release);
        if self.room.load(Ordering::Acquire) {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }
    }
}

#[test]
fn a_local_flush_error_never_requests_an_image_pause() {
    for raw in [true, false] {
        let errors = DiskErrors::for_machine(true);
        let inner = ShortDisk { raw, full_on_flush: true, ..Default::default() };
        let disk = errors.watch(0, Arc::new(inner));
        let space = errors.space.unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        let _hold = space
            .watch(move || {
                sent.send(()).unwrap();
                false
            })
            .unwrap();
        assert_eq!(disk.flush().unwrap_err().raw_os_error(), Some(libc::ENOSPC));
        assert!(received.try_recv().is_err());
        assert!(space.reason().is_none());
    }
}

impl ShortDisk {
    pub(crate) fn make_room(&self) {
        self.room.store(true, Ordering::Release);
    }

    pub(crate) fn flushes(&self) -> usize {
        self.flushes.load(Ordering::Acquire)
    }

    pub(crate) fn check(&self, len: usize, byte: u8) {
        assert_eq!(&self.data.lock().unwrap()[..len], vec![byte; len]);
    }
}

/// Keep this guard until the controller is done. A failing assertion must release its workers too.
pub(crate) struct FullDisk {
    pub(crate) disk: Arc<dyn BlockBackend>,
    pub(crate) inner: Arc<ShortDisk>,
    pub(crate) space: Arc<Space>,
}

impl FullDisk {
    pub(crate) fn new() -> Self {
        let errors = DiskErrors::for_machine(true);
        let inner = Arc::new(ShortDisk::default());
        let disk = errors.watch(0, inner.clone());
        Self { disk, inner, space: errors.space.unwrap() }
    }

    pub(crate) fn hold(&self) -> Watch {
        self.space.watch(|| true).unwrap()
    }

    pub(crate) fn wait(&self) {
        until("disk full", || self.space.parked());
        assert_eq!(self.inner.flushes(), 0);
    }

    pub(crate) fn still_full(&self) {
        self.wait();
        assert!(self.space.continue_with(false, || panic!("flushed"), || panic!("resumed")).is_err());
        assert_eq!(self.inner.writes.load(Ordering::Acquire), 2);
        assert_eq!(self.inner.flushes(), 0);
    }

    pub(crate) fn resume(&self, settle: impl FnOnce() -> Result<(), String>) {
        self.inner.make_room();
        self.space.continue_with(false, settle, || ()).unwrap();
    }
}

pub(crate) fn write(disk: &dyn BlockBackend, byte: u8) -> io::Result<()> {
    let bytes = [byte; 4096];
    // SAFETY: the array stays alive through the call.
    unsafe { disk.writev(0, &[(bytes.as_ptr(), bytes.len())]) }
}

#[test]
fn no_write_completes_on_a_partial_disk_full_until_continue() {
    let full = FullDisk::new();
    let _hold = full.hold();
    let disk = full.disk.clone();
    let writing = thread::spawn(move || write(disk.as_ref(), 7));
    until("write", || full.inner.writes.load(Ordering::Acquire) == 1);
    thread::sleep(Duration::from_millis(30));
    assert!(!writing.is_finished(), "the guest already got an error");
    full.wait();
    let try_again = |auto| full.space.continue_with(auto, || panic!("too early"), || panic!("resumed"));
    assert!(try_again(true).is_err());
    assert_eq!(full.inner.writes.load(Ordering::Acquire), 1);
    assert!(try_again(false).is_err());
    assert_eq!(full.inner.writes.load(Ordering::Acquire), 2);
    assert!(!writing.is_finished());
    full.resume(|| Ok(()));
    writing.join().unwrap().unwrap();
    full.inner.check(4096, 7);
    assert_eq!(full.inner.writes.load(Ordering::Acquire), 3);
    assert!(full.space.reason().is_none());
}

#[test]
fn disk_full_on_two_disks_stops_reset_and_snapshots_and_retries_each_only_once() {
    let errors = DiskErrors::for_machine(true);
    let space = errors.space.as_ref().unwrap();
    let _hold = space.watch(|| true).unwrap();
    let a = Arc::new(ShortDisk::default());
    let b = Arc::new(ShortDisk::default());
    let (one, two) = (errors.watch(2, a.clone()), errors.watch(4, b.clone()));
    let trim = thread::spawn(move || one.discard(0, 512));
    let zero = thread::spawn(move || two.write_zeroes(0, 512, false));
    until("both disks", || space.parked() && space.reason().unwrap()["disks"].as_array().unwrap().len() == 2);
    assert!(!space.reset(true));
    assert!(errors.flush_time().is_err());
    a.make_room();
    assert!(space.continue_with(false, || panic!("still full"), || ()).is_err());
    trim.join().unwrap().unwrap();
    assert!(!zero.is_finished());
    b.make_room();
    assert!(space.continue_with(false, || Err("slow flush".into()), || ()).is_err());
    assert!(space.reason().is_some());
    space.continue_with(false, || Ok(()), || ()).unwrap();
    zero.join().unwrap().unwrap();
    assert_eq!(a.writes.load(Ordering::Acquire), 2);
    assert_eq!(b.writes.load(Ordering::Acquire), 3);
    assert!(space.reset(true));
    assert!(write(errors.watch(1, Arc::new(ShortDisk::default())).as_ref(), 3).is_err());
    assert!(space.reset(false));
}

#[test]
fn ending_with_a_disk_full_releases_the_worker_and_reports_unsaved_data() {
    use crate::storage::last_saves::{EXIT_NOT_SAVED, LastSaves};
    use std::process::Command;

    const CHILD: &str = "GH_DISK_FULL_END";
    if std::env::var_os(CHILD).is_none() {
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", thread::current().name().unwrap(), "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&child.stderr);
        assert_eq!(child.status.code(), Some(EXIT_NOT_SAVED), "{log}");
        assert!(log.contains("gave up on disk 0"), "{log}");
        return;
    }
    let full = FullDisk::new();
    let _hold = full.hold();
    let disk = full.disk.clone();
    let writing = thread::spawn(move || write(disk.as_ref(), 9));
    full.wait();
    let disk = full.disk.clone();
    let saves = LastSaves::new(vec![(
        "disk 0".into(),
        Box::new(move || {
            assert!(writing.join().unwrap().is_err());
            disk.flush().is_ok()
        }),
    )])
    .unwrap();
    assert!(saves.space.set(full.space.clone()).is_ok());
    saves.vcpus_have_ended();
    saves.wait();
}

#[test]
fn a_newer_overlapping_write_cannot_pass_a_partial_disk_full_retry() {
    let full = FullDisk::new();
    let _hold = full.hold();
    let disk = full.disk.clone();
    let first = thread::spawn(move || write(disk.as_ref(), 1));
    full.wait();
    let disk = full.disk.clone();
    let later = thread::spawn(move || write(disk.as_ref(), 2));
    full.resume(|| {
        first.join().unwrap().unwrap();
        later.join().unwrap().unwrap();
        Ok(())
    });
    full.inner.check(4096, 2);
    assert_eq!(full.inner.writes.load(Ordering::Acquire), 3);
}

#[test]
fn a_disk_full_on_a_thread_that_cannot_park_reports_the_error_instead_of_waiting_forever() {
    let full = FullDisk::new();
    let _hold = full.space.watch(|| false).unwrap();
    assert_eq!(write(full.disk.as_ref(), 8).unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    assert!(full.space.reason().is_none());
}

#[test]
#[ignore = "set GH_TEST_TMPFS to a private 1 MiB tmpfs"]
fn a_real_disk_full_keeps_the_partial_write_until_space_is_freed() {
    use crate::storage::{BlockFlushMode, open_raw_backend};
    use std::fs;
    use std::os::unix::fs::FileExt;

    let dir = tempfile::tempdir_in(std::env::var_os("GH_TEST_TMPFS").unwrap()).unwrap();
    let image = dir.path().join("disk");
    fs::File::create_new(&image).unwrap().set_len(2 << 20).unwrap();
    let filler = dir.path().join("filler");
    fs::write(&filler, vec![1; (1 << 20) - 4096]).unwrap();
    let (raw, kind) = open_raw_backend(&image, "raw".into(), BlockFlushMode::Full, false, false).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(0, raw);
    let space = errors.space.unwrap();
    let _hold = space.watch(|| true).unwrap();
    let worker = disk.clone();
    let writing = thread::spawn(move || {
        let bytes = [0x5a; 8192];
        // SAFETY: the array stays alive through both attempts.
        unsafe { worker.writev(0, &[(bytes.as_ptr(), bytes.len())]) }
    });
    until("real ENOSPC", || space.parked() || writing.is_finished());
    assert!(space.parked(), "the request did not stop on ENOSPC");
    let file = fs::File::open(&image).unwrap();
    let mut bytes = [0; 8192];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes[..4096], &[0x5a; 4096]);
    assert_eq!(&bytes[4096..], &[0; 4096]);
    eprintln!("{kind:?} stopped on ENOSPC after 4096 of 8192 bytes");
    fs::remove_file(filler).unwrap();
    space.continue_with(false, || disk.flush().map_err(|e| e.to_string()), || ()).unwrap();
    writing.join().unwrap().unwrap();
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(bytes, [0x5a; 8192]);

    // The throwaway's first partial-cluster write has to copy up from a read-only base.
    use crate::storage::{CowOverlayBackend, FileBlockBackend};
    drop(disk);
    let base = FileBlockBackend::open(&image, "base".into(), BlockFlushMode::None, false, true).unwrap();
    let delta = tempfile::tempfile_in(dir.path()).unwrap();
    let cow = CowOverlayBackend::new(Arc::new(base), delta, BlockFlushMode::None).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(0, Arc::new(cow));
    let space = errors.space.unwrap();
    let _hold = space.watch(|| true).unwrap();
    let filler = dir.path().join("filler");
    fs::write(&filler, vec![1; (1 << 20) - 8192]).unwrap();
    let worker = disk.clone();
    let writing = thread::spawn(move || write(worker.as_ref(), 0x6a));
    until("overlay ENOSPC", || space.parked() || writing.is_finished());
    assert!(space.parked());
    fs::remove_file(filler).unwrap();
    space.continue_with(false, || Ok(()), || ()).unwrap();
    writing.join().unwrap().unwrap();
    // SAFETY: bytes is a local array, writable throughout this read.
    unsafe { disk.readv(0, &mut [(bytes.as_mut_ptr(), bytes.len())]) }.unwrap();
    assert_eq!(&bytes[..4096], &[0x6a; 4096]);
    assert_eq!(&bytes[4096..], &[0x5a; 4096]);
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(bytes, [0x5a; 8192]);
    eprintln!("the throwaway resumed after ENOSPC with its base unchanged");
}

#[test]
fn disk_full_is_opt_in_and_requires_a_way_to_continue() {
    use crate::machine::{CliParseOutcome, MachineConfig};
    let parse = |extra: &[&str]| {
        let options = ["--code", "/fw/code", "--vars", "/fw/vars"];
        MachineConfig::parse_args(options.iter().chain(extra))
    };
    for (mode, wanted) in [("report", false), ("pause", true)] {
        let CliParseOutcome::Run(cfg) = parse(&["--run-dir", "/run", "--on-disk-full", mode]).unwrap() else {
            panic!("no configuration")
        };
        assert_eq!(cfg.pause_on_disk_full, wanted);
    }
    assert!(parse(&["--on-disk-full", "skip"]).is_err());
    assert!(parse(&["--on-disk-full", "pause"]).is_err());
    assert!(!MachineConfig::default().pause_on_disk_full);
    let errors = DiskErrors::default();
    let disk = errors.watch(0, Arc::new(ShortDisk::default()));
    assert_eq!(write(disk.as_ref(), 9).unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    assert_eq!(errors.snapshot()[0].count, 1);
}

#[test]
fn one_continue_covers_disjoint_writes_but_an_overlap_waits_for_the_original() {
    let errors = DiskErrors::for_machine(true);
    let inner = Arc::new(ShortDisk { raw: true, ..Default::default() });
    let disk = errors.watch(0, inner.clone());
    let space = errors.space.as_ref().unwrap();
    let _hold = space.watch(|| true).unwrap();
    let put = |at, byte| {
        let disk = disk.clone();
        thread::spawn(move || {
            let bytes = [byte; 4096];
            // SAFETY: this buffer lives until the request returns.
            unsafe { disk.writev(at, &[(bytes.as_ptr(), bytes.len())]) }
        })
    };
    let first = put(0, 1);
    until("first ENOSPC", || space.parked());
    let later = put(0, 2);
    let disjoint = put(4096, 3);
    until("independent write never reached the disk", || inner.writes.load(Ordering::Acquire) >= 2);
    assert_eq!(inner.writes.load(Ordering::Acquire), 2);
    assert_eq!(space.reason().unwrap()["disks"].as_array().unwrap().len(), 1);
    inner.make_room();
    space
        .continue_with(
            false,
            || {
                for worker in [first, later, disjoint] {
                    worker.join().unwrap().unwrap();
                }
                Ok(())
            },
            || (),
        )
        .unwrap();
    assert_eq!(inner.writes.load(Ordering::Acquire), 5);
    let data = inner.data.lock().unwrap();
    assert_eq!(data[..4096], [2; 4096]);
    assert_eq!(data[4096..8192], [3; 4096]);
    assert!(space.reason().is_none());
    assert!(errors.snapshot().is_empty());
}

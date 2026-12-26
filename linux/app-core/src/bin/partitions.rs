//! `guesthouse-partitions MADE`: serves the disk made around some partitions of a drive to the QEMU
//! that has the other end of the socket at 3, until it lets go. The app starts it with each partition open
//! at 4 and on, and the disk as JSON (`guesthouse_app_core::host_drives::partitions::Made`). See that
//! module.
//!
//! Before it reads a word from QEMU it gives up every path and port (Landlock), as it needs none: what it
//! serves is what it was handed. Nothing outside the partitions can be reached through the made disk.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-partitions runs on Linux only.");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "linux")]
mod linux {
    use guesthouse_app_core::host_drives::partitions::{FIRST_PART_FD, Made, SOCKET_FD};
    use guesthouse_drive_layout::{DeviceError, LayoutDevice, PartIo};
    use guesthouse_nbd_server::{BlockDevice, BlockError, Ended, serve};
    use std::fs::File;
    use std::os::fd::{FromRawFd, RawFd};
    use std::os::unix::fs::FileExt;
    use std::os::unix::net::UnixStream;
    use std::process::ExitCode;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// The partitions, open past the system's cache.
    struct Parts {
        files: Vec<File>,
        /// A flush has failed. The kernel tells of a write it could not put on the drive once, and may have
        /// dropped it by then. So what comes later is still synced, and every flush goes on to say that not
        /// all is saved, as QEMU does of its own files: the guest and the end of the machine would take it
        /// for saved.
        lost: AtomicBool,
        failed: Count,
    }

    /// How often something happened that the guest can bring about as often as it likes.
    #[derive(Default)]
    struct Count(AtomicU64);

    impl Count {
        /// Counts it, and gives the count if this one is to be said: the 1st, 2nd, 4th, 8th and so on, so the
        /// log stays small however many there are.
        fn next(&self) -> Option<u64> {
            let count = self.0.fetch_add(1, Ordering::Relaxed).saturating_add(1);
            count.is_power_of_two().then_some(count)
        }
    }

    impl Parts {
        fn new(files: Vec<File>) -> Self {
            Self { files, lost: AtomicBool::new(false), failed: Count::default() }
        }

        /// Syncs every partition, also after one that failed.
        fn flush_with(&self, sync: impl Fn(&File) -> std::io::Result<()>) -> std::io::Result<()> {
            let failed = self.files.iter().filter_map(|file| sync(file).err()).reduce(|first, _| first);
            if let Some(error) = failed {
                self.lost.store(true, Ordering::Relaxed);
                if let Some(count) = self.failed.next() {
                    eprintln!(
                        "guesthouse-partitions: a partition could not be flushed: {error} (failed flushes: {count})"
                    );
                }
                return Err(error);
            }
            if self.lost.load(Ordering::Relaxed) {
                return Err(std::io::Error::other(
                    "an earlier flush failed, and what was written before it may be lost",
                ));
            }
            Ok(())
        }
    }

    impl PartIo for Parts {
        fn read(&self, index: usize, offset: u64, buffer: &mut [u8]) -> std::io::Result<()> {
            self.files[index].read_exact_at(buffer, offset)
        }

        fn write(&self, index: usize, offset: u64, buffer: &[u8]) -> std::io::Result<()> {
            self.files[index].write_all_at(buffer, offset)
        }

        fn flush(&self) -> std::io::Result<()> {
            self.flush_with(File::sync_data)
        }
    }

    struct Served {
        disk: LayoutDevice<Parts>,
        refused: Count,
    }

    fn block_error(error: DeviceError) -> BlockError {
        match error {
            DeviceError::OutOfRange => BlockError::OutOfRange,
            DeviceError::Refused => BlockError::Refused,
            DeviceError::Io(error) => BlockError::Failed(error.to_string()),
        }
    }

    impl BlockDevice for Served {
        fn block_size(&self) -> u32 {
            self.disk.layout().block_size()
        }

        fn blocks(&self) -> u64 {
            self.disk.layout().blocks()
        }

        fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            self.disk.read(lba, buffer).map_err(block_error)
        }

        fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
            let written = self.disk.write(lba, buffer).map_err(block_error);
            if written == Err(BlockError::Refused)
                && let Some(count) = self.refused.next()
            {
                eprintln!(
                    "guesthouse-partitions: refused a write to block {lba}, which isn't a partition's (refused \
                     writes: {count})"
                );
            }
            written
        }

        fn flush(&self) -> Result<(), BlockError> {
            self.disk.flush().map_err(block_error)
        }
    }

    fn fail(what: impl std::fmt::Display) -> ExitCode {
        eprintln!("guesthouse-partitions: {what}");
        ExitCode::FAILURE
    }

    pub fn main() -> ExitCode {
        let arguments: Vec<String> = std::env::args().skip(1).collect();
        let [said] = &arguments[..] else {
            return fail("usage: guesthouse-partitions MADE, started by the app");
        };
        let made: Made = match serde_json::from_str(said) {
            Ok(made) => made,
            Err(error) => return fail(format!("the disk can't be read: {error}")),
        };
        let layout = match made.layout() {
            Ok(layout) => layout,
            Err(error) => return fail(format!("the disk can't be made: {error}")),
        };
        // SAFETY: the app left the socket and one partition for each of the disk's open at these numbers,
        // for this program alone.
        let stream = unsafe { UnixStream::from_raw_fd(SOCKET_FD) };
        let count = made.partitions.len() as RawFd;
        let parts = (FIRST_PART_FD..FIRST_PART_FD + count).map(|fd| unsafe { File::from_raw_fd(fd) });
        let parts = Parts::new(parts.collect());
        // Nothing more is opened from here on.
        if let Err(error) = guesthouse_jail::landlock::apply(&guesthouse_jail::Plan::default()) {
            eprintln!("guesthouse-partitions: serving without Landlock: {error}");
        }
        let device = LayoutDevice::new(layout, parts);
        device.show();
        let reader = match stream.try_clone() {
            Ok(reader) => reader,
            Err(error) => return fail(format!("the socket: {error}")),
        };
        match serve(reader, stream, &Served { disk: device, refused: Count::default() }) {
            Ok(Ended::Done | Ended::Closed) => ExitCode::SUCCESS,
            Err(error) => fail(error),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::cell::RefCell;
        use std::io::{Error, Result};

        /// The log is in the run folder, and a guest that keeps at it would fill that.
        #[test]
        fn what_a_guest_repeats_is_said_ever_more_rarely() {
            let count = Count::default();
            let said: Vec<u64> = (0..10_000).filter_map(|_| count.next()).collect();
            assert_eq!(said, (0..14).map(|power| 1 << power).collect::<Vec<u64>>());
        }

        #[test]
        fn a_flush_that_failed_once_is_never_forgotten_and_every_partition_is_still_synced() {
            let parts = Parts::new((0..3).map(|_| File::open("/dev/null").unwrap()).collect());
            let answers = RefCell::new(Vec::new());
            let flush = |each: [Result<()>; 3]| {
                *answers.borrow_mut() = each.into();
                let said = parts.flush_with(|_| answers.borrow_mut().remove(0));
                assert!(answers.borrow().is_empty(), "a partition was left out");
                said.map_err(|error| error.to_string())
            };
            assert_eq!(flush([Ok(()), Ok(()), Ok(())]), Ok(()));
            let failed = flush([Ok(()), Err(Error::other("the drive went")), Err(Error::other("again"))]);
            assert_eq!(failed, Err("the drive went".to_owned()));
            // The kernel has told of it, and has nothing more to say.
            assert!(flush([Ok(()), Ok(()), Ok(())]).unwrap_err().contains("may be lost"));
        }
    }
}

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

    /// The partitions, open past the system's cache.
    struct Parts(Vec<File>);

    impl PartIo for Parts {
        fn read(&self, index: usize, offset: u64, buffer: &mut [u8]) -> std::io::Result<()> {
            self.0[index].read_exact_at(buffer, offset)
        }

        fn write(&self, index: usize, offset: u64, buffer: &[u8]) -> std::io::Result<()> {
            self.0[index].write_all_at(buffer, offset)
        }

        fn flush(&self) -> std::io::Result<()> {
            self.0.iter().try_for_each(File::sync_data)
        }
    }

    struct Served(LayoutDevice<Parts>);

    fn block_error(error: DeviceError) -> BlockError {
        match error {
            DeviceError::OutOfRange => BlockError::OutOfRange,
            DeviceError::Refused => BlockError::Refused,
            DeviceError::Io(error) => BlockError::Failed(error.to_string()),
        }
    }

    impl BlockDevice for Served {
        fn block_size(&self) -> u32 {
            self.0.layout().block_size()
        }

        fn blocks(&self) -> u64 {
            self.0.layout().blocks()
        }

        fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
            self.0.read(lba, buffer).map_err(block_error)
        }

        fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
            let written = self.0.write(lba, buffer).map_err(block_error);
            if written == Err(BlockError::Refused) {
                eprintln!("guesthouse-partitions: refused a write to block {lba}, which isn't a partition's");
            }
            written
        }

        fn flush(&self) -> Result<(), BlockError> {
            self.0.flush().map_err(block_error)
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
        let parts = Parts(parts.collect());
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
        match serve(reader, stream, &Served(device)) {
            Ok(Ended::Done | Ended::Closed) => ExitCode::SUCCESS,
            Err(error) => fail(error),
        }
    }
}

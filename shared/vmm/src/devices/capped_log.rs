// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What a guest says on its serial port, in a file held to a size.
//!
//! The launcher reads the file while the guest runs, for what the guest says of its boot, its GPU or its
//! install. A guest can say as much as it likes and the run folder is in memory, so past the size the file
//! keeps its start, says that something was left out, and goes on with the newest. That is also how the
//! launcher keeps QEMU's.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::os::{keep_private, make_private, open_nofollow};

/// Said where the middle was left out, in the words the launcher uses too.
const LEFT_OUT: &[u8] =
    b"\n[Guesthouse: this log reached its size, so what came between here and its start was left out.]\n";

/// A log no bigger than `most` bytes. It needs nothing but its open file, so it goes on in a sandbox.
pub struct CappedLog {
    file: File,
    size: u64,
    most: u64,
}

impl CappedLog {
    /// Opens `path` once without following symlinks and verifies it is a private regular file with
    /// no extra hard links (preventing log truncation from corrupting a linked disk or NVRAM image).
    fn open_verified(path: &Path, read: bool) -> io::Result<File> {
        let mut options = OpenOptions::new();
        make_private(options.create(true));
        if read {
            options.read(true).write(true).truncate(false);
        } else if cfg!(windows) {
            // A file that Windows opens to append to can't be made shorter.
            options.write(true).truncate(false);
        } else {
            options.append(true);
        }
        let file = open_nofollow(&mut options, path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(ErrorKind::InvalidInput, "console log must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() > 1 {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "console log must not have multiple hard links",
                ));
            }
        }
        keep_private(&file)?;
        Ok(file)
    }

    /// Starts the log at `path` anew, as what is there is from an earlier run and maybe another guest's.
    pub fn start(path: &Path, most: u64) -> io::Result<Self> {
        let file = Self::open_verified(path, false)?;
        file.set_len(0)?;
        Ok(Self { file, size: 0, most })
    }

    /// Opens or creates the log at `path` through one verified descriptor, keeping existing output
    /// from earlier in the same run up to `most` bytes without double-opening the path.
    pub fn resume(path: &Path, most: u64) -> io::Result<Self> {
        let mut file = Self::open_verified(path, true)?;
        let len = file.metadata()?.len();
        if len <= most {
            file.seek(SeekFrom::End(0))?;
            return Ok(Self { file, size: len, most });
        }
        let mut kept = Vec::new();
        io::Read::by_ref(&mut file).take(most).read_to_end(&mut kept)?;
        file.set_len(0)?;
        file.seek(SeekFrom::Start(0))?;
        let mut log = Self { file, size: 0, most };
        log.write_all(&kept)?;
        Ok(log)
    }

    fn leave_out_the_middle(&mut self) -> io::Result<()> {
        let start = self.most / 2;
        self.file.set_len(start.min(self.size))?;
        self.size = start.min(self.size);
        self.file.seek(SeekFrom::Start(self.size))?;
        if self.size + LEFT_OUT.len() as u64 <= self.most {
            self.file.write_all(LEFT_OUT)?;
            self.size += LEFT_OUT.len() as u64;
        }
        Ok(())
    }
}

impl Write for CappedLog {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.size + bytes.len() as u64 > self.most {
            self.leave_out_the_middle()?;
        }
        let room = usize::try_from(self.most.saturating_sub(self.size)).unwrap_or(usize::MAX);
        let kept = &bytes[..bytes.len().min(room)];
        self.file.write_all(kept)?;
        self.size += kept.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn a_log_past_its_size_keeps_its_start_and_its_newest_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serial.log");
        fs::write(&path, "nvfwd-gpu off another guest's\n").unwrap();
        let most = 4096;
        let mut log = CappedLog::start(&path, most).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"", "nothing of an earlier run is read as this one's");
        log.write_all(b"first boot line\n").unwrap();
        for _ in 0..20 * most / 64 {
            log.write_all(&[b'x'; 64]).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= most);
        }
        log.write_all(b"\nthe newest line\n").unwrap();
        let kept = fs::read(&path).unwrap();
        assert!(kept.starts_with(b"first boot line\n"));
        assert!(kept.ends_with(b"\nthe newest line\n"));
        assert_eq!(kept.windows(LEFT_OUT.len()).filter(|part| *part == LEFT_OUT).count(), 1);
    }

    #[test]
    fn one_write_bigger_than_the_whole_size_still_fits() {
        let dir = tempfile::tempdir().unwrap();
        for most in [10, 500] {
            let path = dir.path().join("serial.log");
            CappedLog::start(&path, most).unwrap().write_all(&[b'y'; 9000]).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= most);
        }
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_console_log_is_rejected_without_truncating_target() {
        let dir = tempfile::tempdir().unwrap();
        let vars = dir.path().join("vars.fd");
        let linked = dir.path().join("console.log");
        fs::write(&vars, b"precious-nvram-contents").unwrap();
        fs::hard_link(&vars, &linked).unwrap();
        assert!(CappedLog::start(&linked, 4096).is_err());
        assert!(CappedLog::resume(&linked, 4096).is_err());
        assert_eq!(fs::read(&vars).unwrap(), b"precious-nvram-contents");
    }

    #[test]
    fn resume_keeps_existing_output_and_caps_oversized_file_via_single_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("console.log");
        fs::write(&path, b"first boot\n").unwrap();
        let mut log = CappedLog::resume(&path, 128).unwrap();
        log.write_all(b"second boot\n").unwrap();
        drop(log);
        assert_eq!(fs::read(&path).unwrap(), b"first boot\nsecond boot\n");

        let oversized = dir.path().join("big.log");
        fs::write(&oversized, vec![b'z'; 512]).unwrap();
        let mut log = CappedLog::resume(&oversized, 128).unwrap();
        log.write_all(b"tail\n").unwrap();
        drop(log);
        let bytes = fs::read(&oversized).unwrap();
        assert!(bytes.len() <= 128);
        assert!(bytes.ends_with(b"tail\n"));
    }
}

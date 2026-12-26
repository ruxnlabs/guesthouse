// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Says to every other program what this process does with an image, so that no second VMM writes to an
//! image this one uses.
//!
//! On Linux that is the way QEMU and `qemu-img` say it and look for it, so they don't either. Each user of an
//! image holds shared locks on single bytes of the file, which mark a place and not data: one byte for each
//! thing it does with the image, and one for each thing it can't have anybody else do. It then looks whether
//! anybody holds the opposite byte. On macOS, and for a file only one VM ever has, it is one lock on the
//! whole file (`flock`), shared among those who only read.
//!
//! The locks belong to the open file, so they last as long as the descriptor that serves the guest, over any
//! restart of the guest, and go with the process however it ends. Only starting to use an image can be
//! refused for them; reads and writes never are.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};

/// The last user of the image can take a moment to go: the kernel ends a killed process's requests to the
/// disk after the process itself, and the file is open until then.
const LAST_USER_LEAVES: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(50);

/// Marks `image` as used by this process, to write unless `read_only`, for as long as it is open. Fails if
/// somebody else's use of it and this one don't go together.
pub(super) fn claim(image: &File, read_only: bool) -> io::Result<()> {
    claim_within(image, read_only, LAST_USER_LEAVES)
}

/// Has `file` for this process alone, for as long as it is open.
pub(crate) fn claim_alone(file: &File) -> io::Result<()> {
    claim_by(LAST_USER_LEAVES, || flock(file, false))
}

fn claim_within(image: &File, read_only: bool, patience: Duration) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    return claim_by(patience, || {
        let taken = bytes::try_claim(image, read_only)?;
        if taken.is_some() {
            // Nothing of a claim that failed is left to stop somebody else meanwhile.
            bytes::let_go(image)?;
        }
        Ok(taken)
    });
    #[cfg(not(target_os = "linux"))]
    claim_by(patience, || flock(image, read_only))
}

/// Tries until nobody is in the way, or `patience` is over.
fn claim_by(patience: Duration, mut attempt: impl FnMut() -> io::Result<Option<Taken>>) -> io::Result<()> {
    let end = Instant::now() + patience;
    loop {
        let taken = match attempt() {
            Ok(None) => return Ok(()),
            Ok(Some(taken)) => taken,
            // Some network filesystems have no locks. QEMU goes on without them there too.
            Err(err) if has_no_locks(&err) => {
                eprintln!("guesthouse-vmm: no lock can be had on a disk image: {err}");
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if Instant::now() >= end {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, taken.why()));
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}

/// How another program's use of the image stands in the way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Taken {
    Written,
    #[cfg(target_os = "linux")]
    NotToBeWritten,
    /// Read or written. A lock on the whole file doesn't tell.
    Open,
}

impl Taken {
    fn why(self) -> &'static str {
        match self {
            Self::Written => {
                "the disk image is in use: another VM or program has it open to write. Stop that one first"
            }
            #[cfg(target_os = "linux")]
            Self::NotToBeWritten => {
                "the disk image is in use: another VM or program reads it and it can't be written meanwhile. \
                 Stop that one first"
            }
            Self::Open => "the file is in use: another VM or program has it open. Stop that one first",
        }
    }
}

/// One lock on the whole file, shared if it is only read.
fn flock(file: &File, read_only: bool) -> io::Result<Option<Taken>> {
    let kind = if read_only { libc::LOCK_SH } else { libc::LOCK_EX };
    loop {
        // SAFETY: the descriptor is open, and the call has no pointer arguments.
        if unsafe { libc::flock(file.as_raw_fd(), kind | libc::LOCK_NB) } == 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        match err.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => {
                return Ok(Some(if read_only { Taken::Written } else { Taken::Open }));
            }
            _ => return Err(err),
        }
    }
}

fn has_no_locks(err: &io::Error) -> bool {
    // Two of them are one number on Linux.
    let none = [libc::ENOLCK, libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS, libc::EINVAL];
    err.raw_os_error().is_some_and(|code| none.contains(&code))
}

/// QEMU's locks on single bytes.
#[cfg(target_os = "linux")]
mod bytes {
    use super::*;

    /// The byte that says "I do this", for the first thing in [`Use`].
    pub(super) const DOES: i64 = 100;
    /// The byte that says "nobody else may do this".
    const FORBIDS: i64 = 200;
    /// All bytes either can be, for letting go of them.
    const SPAN: i64 = 150;

    /// What can be done with an image, by the distance of its byte. Between writing and resizing is writing
    /// what is there already, which a VMM neither does by itself nor minds.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    #[repr(i64)]
    pub(super) enum Use {
        Read = 0,
        Write = 1,
        Resize = 3,
    }

    /// Nobody may write to an image a guest has, or change its size. Others may read one that is only read.
    const FORBIDDEN: [Use; 2] = [Use::Write, Use::Resize];

    pub(super) fn let_go(image: &File) -> io::Result<()> {
        set(image, libc::F_UNLCK, DOES, SPAN)
    }

    pub(super) fn try_claim(image: &File, read_only: bool) -> io::Result<Option<Taken>> {
        let uses: &[Use] = if read_only { &[Use::Read] } else { &[Use::Read, Use::Write] };
        // First say it, then look: of two that start at once, at least one sees the other.
        let said = uses.iter().map(|&what| DOES + what as i64);
        for byte in said.chain(FORBIDDEN.map(|what| FORBIDS + what as i64)) {
            match set(image, libc::F_RDLCK, byte, 1) {
                // A program that isn't QEMU can lock the whole file.
                Err(err) if matches!(err.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) => {
                    return Ok(Some(Taken::Written));
                }
                other => other?,
            }
        }
        for what in FORBIDDEN {
            if held_by_another(image, DOES + what as i64)? {
                return Ok(Some(Taken::Written));
            }
        }
        for &what in uses {
            if held_by_another(image, FORBIDS + what as i64)? {
                return Ok(Some(Taken::NotToBeWritten));
            }
        }
        Ok(None)
    }

    fn place(kind: libc::c_int, start: i64, len: i64) -> libc::flock {
        // SAFETY: a plain C struct of numbers, for which zero is valid, and the pid has to be zero.
        let mut lock: libc::flock = unsafe { std::mem::zeroed() };
        lock.l_type = kind as _;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_start = start;
        lock.l_len = len;
        lock
    }

    fn set(image: &File, kind: libc::c_int, start: i64, len: i64) -> io::Result<()> {
        let lock = place(kind, start, len);
        loop {
            // SAFETY: the descriptor is open and `lock` is live for the call, which only reads it.
            if unsafe { libc::fcntl(image.as_raw_fd(), libc::F_OFD_SETLK, &raw const lock) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// Whether another open of the file has any lock on `byte`. This one's own are never found.
    pub(super) fn held_by_another(image: &File, byte: i64) -> io::Result<bool> {
        let mut lock = place(libc::F_WRLCK, byte, 1);
        // SAFETY: the descriptor is open and `lock` is live and writable for the call.
        if unsafe { libc::fcntl(image.as_raw_fd(), libc::F_OFD_GETLK, &raw mut lock) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(i32::from(lock.l_type) != libc::F_UNLCK)
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    #[cfg(target_os = "linux")]
    use std::process::{Command, Output};

    use super::super::{BlockFlushMode, open_raw_backend};
    #[cfg(target_os = "linux")]
    use super::bytes::{DOES, Use, held_by_another};
    use super::*;

    fn image() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("disk.raw");
        std::fs::write(&path, vec![0u8; 1 << 20]).unwrap();
        (dir, path)
    }

    fn opened(path: &Path, read_only: bool) -> File {
        File::options().read(true).write(!read_only).open(path).unwrap()
    }

    fn at_once(image: &File, read_only: bool) -> io::Result<()> {
        claim_within(image, read_only, Duration::ZERO)
    }

    /// For a claim that nothing is in the way of. A process that another test starts has a copy of every
    /// open image until its program runs, and a copy keeps the lock.
    fn soon(image: &File, read_only: bool) -> io::Result<()> {
        claim_within(image, read_only, Duration::from_secs(5))
    }

    #[test]
    fn readers_share_an_image_and_a_writer_has_it_alone() {
        let (_dir, path) = image();
        for (first, second, together) in
            [(true, true, true), (true, false, false), (false, true, false), (false, false, false)]
        {
            let (one, other) = (opened(&path, first), opened(&path, second));
            soon(&one, first).unwrap();
            let claimed = if together { soon(&other, second) } else { at_once(&other, second) };
            assert_eq!(claimed.is_ok(), together, "read-only: {first} then {second}");
            if let Err(err) = claimed {
                assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
                assert!(err.to_string().contains("in use"), "{err}");
            }
            drop(one);
            soon(&other, second).unwrap();
        }
    }

    #[test]
    fn a_claim_that_fails_leaves_nothing_in_the_way_of_the_next() {
        let (_dir, path) = image();
        let (reader, refused, other_reader) =
            (opened(&path, true), opened(&path, false), opened(&path, true));
        soon(&reader, true).unwrap();
        at_once(&refused, false).unwrap_err();
        soon(&other_reader, true).unwrap();
    }

    #[test]
    fn a_claim_waits_for_the_last_user_to_go() {
        let (_dir, path) = image();
        let last = opened(&path, false);
        at_once(&last, false).unwrap();
        let leaves = std::thread::spawn(move || {
            std::thread::sleep(LOOK_AGAIN * 2);
            drop(last);
        });
        claim(&opened(&path, false), false).unwrap();
        leaves.join().unwrap();
    }

    #[test]
    fn a_disk_that_a_guest_has_is_refused_to_the_next_until_it_is_closed() {
        let (_dir, path) = image();
        let open = |read_only| open_raw_backend(&path, "disk".into(), BlockFlushMode::None, false, read_only);
        let first = open(false).unwrap();
        for read_only in [false, true] {
            assert_eq!(open(read_only).err().unwrap().kind(), io::ErrorKind::ResourceBusy);
        }
        drop(first);
        let _readers = [open(true).unwrap(), open(true).unwrap()];
    }

    #[test]
    fn a_file_for_one_vm_alone_is_not_even_shared_with_a_reader() {
        let (_dir, path) = image();
        let first = opened(&path, false);
        claim_alone(&first).unwrap();
        let next = opened(&path, false);
        let refused = claim_by(Duration::ZERO, || flock(&next, true)).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        drop(first);
        claim_alone(&next).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn qemu_writes(path: &Path) -> Option<Output> {
        Command::new("qemu-io").args(["-f", "raw", "-c", "write 0 512"]).arg(path).output().ok()
    }

    /// What this is for on Linux. Not every PC that builds this has QEMU's tools. (`qemu-img info` minds no
    /// lock on a raw image, as it reads nothing of one that can change.)
    #[cfg(target_os = "linux")]
    #[test]
    fn qemu_and_this_vmm_see_each_others_use_of_an_image() {
        let (_dir, path) = image();
        let Some(free) = qemu_writes(&path) else { return };
        if !free.status.success() {
            // Nor does it run everywhere it is found, as under an emulator of another processor.
            return eprintln!("qemu-io can't write to a free image: {free:?}");
        }
        let open = |read_only| open_raw_backend(&path, "disk".into(), BlockFlushMode::None, false, read_only);
        for read_only in [false, true] {
            let used = open(read_only).unwrap();
            let refused = qemu_writes(&path).unwrap();
            assert!(!refused.status.success(), "QEMU writes to an image that a guest has");
            let why = String::from_utf8_lossy(&refused.stderr);
            assert!(why.contains("Failed to get \"write\" lock"), "{why}");
            drop(used);
        }

        // And the other way round: a QEMU that writes to it.
        let mut writer = Command::new("qemu-io")
            .args(["-f", "raw"])
            .arg(&path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let probe = opened(&path, true);
        let end = Instant::now() + Duration::from_secs(10);
        while !held_by_another(&probe, DOES + Use::Write as i64).unwrap() {
            assert!(Instant::now() < end, "qemu-io never said it writes");
            std::thread::sleep(LOOK_AGAIN);
        }
        for read_only in [false, true] {
            let err = claim_within(&opened(&path, read_only), read_only, Duration::ZERO).unwrap_err();
            assert!(err.to_string().contains("open to write"), "{err}");
        }
        drop(writer.stdin.take());
        assert!(writer.wait().unwrap().success());
        open(false).unwrap();
    }
}

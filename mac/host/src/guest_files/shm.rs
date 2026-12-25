// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Guesthouse-Bus BAR 4 shared-memory fast-path (`guesthouse-stream.shm`, Ch 2 RX ring) for drag-and-drop
//! file transfer into the guest.

use super::{
    BUS_STREAM_FILES, DROP_TIMEOUT, Entry, LEGACY_BUS_STREAM_FILES, NEXT_TRANSFER_ID, TransferReport,
};
use crate::guest_channel;
use crate::input_ring::{
    GH_BUS_RING_MAGIC, GH_BUS_RING_VERSION, GH_IRQ_ALWAYS, GH_IRQ_ARMED, GH_IRQ_FIRED, GhRingHdr,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{Ordering, fence};
use std::time::{Duration, Instant};

const SHM_CHUNK_BYTES: usize = 1024 * 1024;
const DROP_RING_RESET: &str = "Guesthouse-Bus drop ring was reset during file transfer.";

pub(super) const BUS_STREAM_SHM_SIZE: usize = 12 * 1024 * 1024;
/// Ch 2 (`drop`) Host → Guest RX ring inside the 12 MiB `guesthouse-stream.shm` slice.
pub(super) const DROP_RX_HDR_OFFSET: usize = 0x35_4000;
pub(super) const DROP_RX_DATA_OFFSET: usize = 0x35_8000;
pub(super) const DROP_RX_DATA_SIZE: usize = 0x40_0000; // 4 MiB
pub(super) const DROP_RX_DATA_MASK: usize = DROP_RX_DATA_SIZE - 1;
pub(super) const DROP_CHANNEL_WAKE_BYTE: u8 = 2;

const _: () = {
    assert!(DROP_RX_DATA_SIZE.is_power_of_two());
    assert!(DROP_RX_DATA_OFFSET - DROP_RX_HDR_OFFSET == 0x4000);
    assert!(DROP_RX_DATA_OFFSET + DROP_RX_DATA_SIZE <= BUS_STREAM_SHM_SIZE);
};

pub(super) struct DropShmChannel {
    base: NonNull<u8>,
    map_size: usize,
    wake_fd: OwnedFd,
    space_fd: Option<OwnedFd>,
}

impl DropShmChannel {
    pub(super) fn try_open(run_dir: &Path) -> Option<Self> {
        let open = |[shm, wake, space]: [&str; 3]| -> io::Result<_> {
            let file = File::options()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(run_dir.join(shm))?;
            let wake = File::options()
                .write(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
                .open(run_dir.join(wake))?;
            Ok((file, OwnedFd::from(wake), run_dir.join(space)))
        };
        let (shm_fd, wake_fd, space_path) = match open(BUS_STREAM_FILES) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => open(LEGACY_BUS_STREAM_FILES).ok()?,
            result => result.ok()?,
        };
        let metadata = shm_fd.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        let file_len = usize::try_from(metadata.len()).ok()?;
        let min_len = DROP_RX_DATA_OFFSET + DROP_RX_DATA_SIZE;
        if file_len < min_len {
            return None;
        }
        let map_size = file_len.min(BUS_STREAM_SHM_SIZE);

        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                map_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                shm_fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return None;
        }
        let base = NonNull::new(mapped.cast::<u8>())?;

        let valid = {
            // SAFETY: `map_size >= DROP_RX_DATA_OFFSET + DROP_RX_DATA_SIZE > DROP_RX_HDR_OFFSET + 512`.
            let hdr = unsafe { &*(base.as_ptr().add(DROP_RX_HDR_OFFSET) as *const GhRingHdr) };
            hdr.magic.load(Ordering::Acquire) == GH_BUS_RING_MAGIC
                && hdr.version.load(Ordering::Relaxed) == GH_BUS_RING_VERSION
                && hdr.data_offset.load(Ordering::Relaxed) as usize
                    == (DROP_RX_DATA_OFFSET - DROP_RX_HDR_OFFSET)
                && hdr.data_size.load(Ordering::Relaxed) as usize == DROP_RX_DATA_SIZE
        };
        if !valid {
            unsafe { libc::munmap(base.as_ptr().cast(), map_size) };
            return None;
        }

        // SAFETY: wake_fd remains open for the life of this channel.
        unsafe {
            libc::fcntl(wake_fd.as_raw_fd(), libc::F_SETNOSIGPIPE, 1);
        }
        let space_fd = File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(space_path)
            .ok()
            .map(OwnedFd::from);

        Some(Self { base, map_size, wake_fd, space_fd })
    }

    #[inline]
    fn hdr(&self) -> &GhRingHdr {
        // SAFETY: `map_size >= DROP_RX_DATA_OFFSET + DROP_RX_DATA_SIZE`.
        unsafe { &*(self.base.as_ptr().add(DROP_RX_HDR_OFFSET) as *const GhRingHdr) }
    }

    #[inline]
    fn data_ptr(&self) -> *mut u8 {
        // SAFETY: `map_size >= DROP_RX_DATA_OFFSET + DROP_RX_DATA_SIZE`.
        unsafe { self.base.as_ptr().add(DROP_RX_DATA_OFFSET) }
    }

    fn maybe_wake(&self) -> Result<(), String> {
        let hdr = self.hdr();
        let irq = hdr.irq_state.load(Ordering::Acquire);
        let should_wake = if irq == GH_IRQ_ALWAYS {
            true
        } else if irq == GH_IRQ_ARMED {
            hdr.irq_state
                .compare_exchange(GH_IRQ_ARMED, GH_IRQ_FIRED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        } else {
            false
        };
        if !should_wake {
            return Ok(());
        }
        let byte = DROP_CHANNEL_WAKE_BYTE;
        // SAFETY: 1-byte stack buffer, non-blocking fd with F_SETNOSIGPIPE.
        let rc = unsafe { libc::write(self.wake_fd.as_raw_fd(), (&byte as *const u8).cast(), 1) };
        if rc == 1 {
            hdr.prod_kicks.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EAGAIN) | Some(libc::EINTR) => Ok(()),
            _ => Err(format!("Could not wake Guesthouse-Bus drop channel: {err}")),
        }
    }

    fn wait_for_space(
        &mut self,
        head: u64,
        deadline: Instant,
        check: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        let hdr = self.hdr();
        hdr.prod_sleeping.store(1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        if head.wrapping_sub(hdr.tail.load(Ordering::Acquire)) < DROP_RX_DATA_SIZE as u64 {
            hdr.prod_sleeping.store(0, Ordering::Release);
            return Ok(());
        }
        if let Err(err) = self.maybe_wake() {
            hdr.prod_sleeping.store(0, Ordering::Release);
            return Err(err);
        }
        if let Err(err) = check() {
            hdr.prod_sleeping.store(0, Ordering::Release);
            return Err(err);
        }
        let now = Instant::now();
        if now >= deadline {
            hdr.prod_sleeping.store(0, Ordering::Release);
            return Err("Timed out waiting for guest to drain shared-memory drop ring.".to_owned());
        }
        let wait_ms = deadline.saturating_duration_since(now).as_millis().min(50) as i32;
        if let Some(space_fd) = self.space_fd.as_ref() {
            let mut pfd = libc::pollfd { fd: space_fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms.max(1)) };
            if rc > 0 {
                if (pfd.revents & libc::POLLIN) != 0 {
                    let mut sink = [0u8; 64];
                    while unsafe { libc::read(space_fd.as_raw_fd(), sink.as_mut_ptr().cast(), sink.len()) }
                        > 0
                    {}
                } else if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0 {
                    // Writer side not open yet or closed: avoid busy-spinning on POLLHUP.
                    self.space_fd = None;
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.hdr().prod_sleeping.store(0, Ordering::Release);
        Ok(())
    }

    fn write_all(&mut self, data: &[u8], check: &impl Fn() -> Result<(), String>) -> Result<(), String> {
        let initial_epoch = self.hdr().epoch.load(Ordering::Acquire);
        let mut off = 0usize;
        let mut deadline = Instant::now() + DROP_TIMEOUT;
        while off < data.len() {
            check()?;
            let (head, free) = {
                let hdr = self.hdr();
                if hdr.magic.load(Ordering::Acquire) != GH_BUS_RING_MAGIC {
                    return Err("Guesthouse-Bus stream ring closed during file transfer.".to_owned());
                }
                let head = hdr.head.load(Ordering::Relaxed);
                let tail = hdr.tail.load(Ordering::Acquire);
                if hdr.epoch.load(Ordering::Acquire) != initial_epoch {
                    return Err(DROP_RING_RESET.to_owned());
                }
                let used = head.wrapping_sub(tail);
                if used > DROP_RX_DATA_SIZE as u64 {
                    return Err("Guesthouse-Bus drop ring indices are corrupt.".to_owned());
                }
                (head, (DROP_RX_DATA_SIZE as u64 - used) as usize)
            };
            if free == 0 {
                self.hdr().prod_full.fetch_add(1, Ordering::Relaxed);
                self.wait_for_space(head, deadline, check)?;
                continue;
            }
            let n = (data.len() - off).min(free);
            let pos = (head as usize) & DROP_RX_DATA_MASK;
            let first = n.min(DROP_RX_DATA_SIZE - pos);
            let ring_data = self.data_ptr();
            // SAFETY: `[pos, pos + first)` and `[0, n - first)` lie within the free region of the
            // 4 MiB ring buffer and cannot overlap `data`.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr().add(off), ring_data.add(pos), first);
                if n > first {
                    std::ptr::copy_nonoverlapping(data.as_ptr().add(off + first), ring_data, n - first);
                }
            }
            // A reset can race even the copy itself. Never publish over a changed cursor.
            let hdr = self.hdr();
            if hdr.epoch.load(Ordering::Acquire) != initial_epoch
                || hdr
                    .head
                    .compare_exchange(head, head.wrapping_add(n as u64), Ordering::Release, Ordering::Relaxed)
                    .is_err()
            {
                return Err(DROP_RING_RESET.to_owned());
            }
            fence(Ordering::SeqCst);
            if hdr.epoch.load(Ordering::Acquire) != initial_epoch {
                return Err(DROP_RING_RESET.to_owned());
            }
            self.maybe_wake()?;
            off += n;
            deadline = Instant::now() + DROP_TIMEOUT;
        }
        Ok(())
    }
}

impl Drop for DropShmChannel {
    fn drop(&mut self) {
        // SAFETY: `self.base` was returned by `mmap(..., self.map_size, ...)`.
        unsafe {
            libc::munmap(self.base.as_ptr().cast(), self.map_size);
        }
    }
}

pub(super) fn transfer_files_shm(
    entries: Vec<Entry>,
    connection: &mut BufReader<UnixStream>,
    shm: &mut DropShmChannel,
    check: impl Fn() -> Result<(), String>,
) -> Result<TransferReport, String> {
    let mut sent = Vec::with_capacity(entries.len());
    let mut total_sent = 0u64;
    let mut buf = vec![0u8; SHM_CHUNK_BYTES];

    for entry in entries {
        check()?;
        let mut file =
            File::open(&entry.source).map_err(|e| format!("Cannot read {}: {e}", entry.source.display()))?;
        let tid = format!("drop-{}-{}", std::process::id(), NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed));
        let begin = json!({
            "op": "drop_begin",
            "id": tid,
            "name": entry.guest_name,
            "bytes": entry.bytes,
            "drop_shm": 1,
        });
        let begin_reply = guest_channel::exchange(connection, &begin)?;
        if begin_reply["ready"].as_bool() != Some(true) {
            return Err("Guest agent did not signal readiness for shared-memory drop.".to_owned());
        }

        let mut remaining = entry.bytes;
        let mut hasher = Sha256::new();
        while remaining != 0 {
            check()?;
            let n = remaining.min(SHM_CHUNK_BYTES as u64) as usize;
            let chunk = &mut buf[..n];
            file.read_exact(chunk).map_err(|e| format!("Failed reading {}: {e}", entry.source.display()))?;
            hasher.update(&*chunk);
            shm.write_all(chunk, &check)?;
            remaining -= n as u64;
        }
        let mut extra = [0u8; 1];
        match file.read(&mut extra) {
            Ok(0) => {}
            Ok(_) => return Err(format!("Dropped file grew while being sent: {}", entry.source.display())),
            Err(e) => return Err(format!("Failed reading {}: {e}", entry.source.display())),
        }

        let checksum: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
        let end = json!({ "op": "drop_end", "id": tid, "sha256": checksum });
        let reply = guest_channel::exchange(connection, &end)?;
        sent.push(reply["name"].as_str().map(str::to_owned).unwrap_or(entry.guest_name));
        total_sent += entry.bytes;
    }

    Ok(TransferReport { sent, bytes: total_sent })
}

#[test]
fn drop_prefers_the_current_stream_and_keeps_each_pair_of_wakes_with_its_ring() {
    use std::io::Write;
    use std::mem::offset_of;
    use std::os::unix::fs::FileExt;

    let dir = tempfile::tempdir().unwrap();
    let create = |[shm, wake, space]: [&str; 3], epoch: u32| {
        let file = File::create(dir.path().join(shm)).unwrap();
        file.set_len(BUS_STREAM_SHM_SIZE as u64).unwrap();
        for (offset, value) in [
            (offset_of!(GhRingHdr, magic), GH_BUS_RING_MAGIC),
            (offset_of!(GhRingHdr, version), GH_BUS_RING_VERSION),
            (offset_of!(GhRingHdr, data_offset), (DROP_RX_DATA_OFFSET - DROP_RX_HDR_OFFSET) as u32),
            (offset_of!(GhRingHdr, data_size), DROP_RX_DATA_SIZE as u32),
            (offset_of!(GhRingHdr, epoch), epoch),
        ] {
            file.write_all_at(&value.to_ne_bytes(), (DROP_RX_HDR_OFFSET + offset) as u64).unwrap();
        }
        (super::tests::fifo(&dir.path().join(wake)), super::tests::fifo(&dir.path().join(space)))
    };
    let check = |(mut wake, mut space): (File, File), epoch: u32| {
        let mut channel = DropShmChannel::try_open(dir.path()).unwrap();
        assert_eq!(channel.hdr().epoch.load(Ordering::Acquire), epoch);
        channel.write_all(b"file", &|| Ok(())).unwrap();
        let mut byte = [0];
        wake.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [DROP_CHANNEL_WAKE_BYTE]);
        space.write_all(&[1]).unwrap();
        File::from(channel.space_fd.take().unwrap()).read_exact(&mut byte).unwrap();
        assert_eq!(byte, [1]);
    };
    let legacy = create(["kosm-stream.shm", "kosm-stream.wake", "kosm-drop-space.wake"], 1);
    let current =
        create(["guesthouse-stream.shm", "guesthouse-stream.wake", "guesthouse-drop-space.wake"], 2);
    check(current, 2);
    std::fs::remove_file(dir.path().join("guesthouse-stream.shm")).unwrap();
    check(legacy, 1);
}

#[test]
fn reset_mid_write_aborts_the_rest_of_the_drop() {
    // SAFETY: anonymous writable mapping with the same size as the real stream file.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            BUS_STREAM_SHM_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    assert_ne!(mapped, libc::MAP_FAILED);
    let (wake, _reader) = UnixStream::pair().unwrap();
    let mut channel = DropShmChannel {
        base: NonNull::new(mapped.cast()).unwrap(),
        map_size: BUS_STREAM_SHM_SIZE,
        wake_fd: wake.into(),
        space_fd: None,
    };
    // SAFETY: the aligned header is inside the live mapping owned by `channel`.
    let hdr = unsafe { &*mapped.byte_add(DROP_RX_HDR_OFFSET).cast::<GhRingHdr>() };
    hdr.magic.store(GH_BUS_RING_MAGIC, Ordering::Release);
    hdr.epoch.store(1, Ordering::Release);
    // Only the first byte fits before the next cancellation check.
    hdr.head.store(DROP_RX_DATA_SIZE as u64 - 1, Ordering::Release);
    let result = channel.write_all(b"ab", &|| {
        if hdr.head.load(Ordering::Acquire) == DROP_RX_DATA_SIZE as u64 {
            hdr.epoch.store(2, Ordering::Release);
            hdr.head.store(0, Ordering::Release);
            hdr.tail.store(0, Ordering::Release);
        }
        Ok(())
    });
    assert_eq!(result.unwrap_err(), DROP_RING_RESET);
    assert_eq!(hdr.epoch.load(Ordering::Acquire), 2);
    assert_eq!(hdr.head.load(Ordering::Acquire), 0);
    channel.write_all(b"new", &|| Ok(())).unwrap();
    assert_eq!(hdr.head.load(Ordering::Acquire), 3);
}

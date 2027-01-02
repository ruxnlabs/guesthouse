//! Lock-free, bounded reader for Mesa's `kosm_lens_feed.h` shared-memory present ring
//! (`<KOSM_LENS_DIR>/present-<pid>.bin`).

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{Ordering, fence};

/// Little-endian magic `"1DFL"`, written last with atomic release by Mesa.
pub const FEED_MAGIC: u32 = 0x4c46_4431;
pub const FEED_VERSION: u32 = 1;
pub const FEED_HEADER_SIZE: usize = 64;
pub const FEED_ENTRY_SIZE: usize = 48;
pub const FEED_RING_LEN: usize = 4096;
pub const FEED_TOTAL_SIZE: usize = FEED_HEADER_SIZE + FEED_RING_LEN * FEED_ENTRY_SIZE;
pub const FEED_CLOCK_HZ: u64 = 1_000_000_000;
const WRITE_COUNT_OFFSET: usize = 32;

/// Memory bounds protecting the exec-agent from hostile or runaway guest feeds.
pub const MAX_FEED_PIDS: usize = 64;
pub const MAX_ENTRIES_PER_PID: usize = 65_536;
pub const MAX_TOTAL_ENTRIES: usize = 131_072;
#[cfg(target_os = "linux")]
const MAX_DIR_ENTRIES: usize = 1024;

/// Decoded 64-byte header matching `kosm_lens_feed.h` byte-for-byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedHeader {
    pub magic: u32,
    pub version: u32,
    pub size: u32,
    pub ring_len: u32,
    pub pid: u32,
    pub arch: u32,
    pub clock_hz: u64,
    pub write_count: u64,
    pub writer_lock: u32,
    pub reserved0: u32,
    pub reserved: [u64; 2],
}

/// Decoded 48-byte present ring entry matching `kosm_lens_feed.h` byte-for-byte.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedEntry {
    pub frame_no: u64,
    pub present_start_ns: u64,
    pub present_end_ns: u64,
    pub commit_no: u64,
    pub open_serial: u32,
    pub ctx_index: u16,
    pub queue_index: u16,
    pub width: u32,
    pub height: u32,
}

fn read_u16(buf: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([buf[offset], buf[offset + 1]])
}

fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]])
}

fn read_u64(buf: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
        buf[offset + 4],
        buf[offset + 5],
        buf[offset + 6],
        buf[offset + 7],
    ])
}

pub fn parse_header(buf: &[u8]) -> Option<FeedHeader> {
    if buf.len() < FEED_HEADER_SIZE {
        return None;
    }
    Some(FeedHeader {
        magic: read_u32(buf, 0),
        version: read_u32(buf, 4),
        size: read_u32(buf, 8),
        ring_len: read_u32(buf, 12),
        pid: read_u32(buf, 16),
        arch: read_u32(buf, 20),
        clock_hz: read_u64(buf, 24),
        write_count: read_u64(buf, WRITE_COUNT_OFFSET),
        writer_lock: read_u32(buf, 40),
        reserved0: read_u32(buf, 44),
        reserved: [read_u64(buf, 48), read_u64(buf, 56)],
    })
}

pub fn validate_header(header: &FeedHeader, expected_pid: u32) -> bool {
    header.magic == FEED_MAGIC
        && header.version == FEED_VERSION
        && header.size == FEED_TOTAL_SIZE as u32
        && header.ring_len == FEED_RING_LEN as u32
        && header.pid != 0
        && header.pid == expected_pid
        && header.clock_hz == FEED_CLOCK_HZ
}

pub fn parse_entry(buf: &[u8]) -> Option<FeedEntry> {
    if buf.len() < FEED_ENTRY_SIZE {
        return None;
    }
    Some(FeedEntry {
        frame_no: read_u64(buf, 0),
        present_start_ns: read_u64(buf, 8),
        present_end_ns: read_u64(buf, 16),
        commit_no: read_u64(buf, 24),
        open_serial: read_u32(buf, 32),
        ctx_index: read_u16(buf, 36),
        queue_index: read_u16(buf, 38),
        width: read_u32(buf, 40),
        height: read_u32(buf, 44),
    })
}

pub fn is_valid_entry(entry: &FeedEntry) -> bool {
    entry.frame_no >= 1 && entry.present_start_ns > 0 && entry.present_end_ns >= entry.present_start_ns
}

/// Parses a feed filename strictly matching `present-<pid>.bin` with canonical non-zero decimal PID.
pub fn parse_feed_filename(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("present-")?.strip_suffix(".bin")?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u32>().ok().filter(|&pid| pid != 0)
}

/// One retained present entry tagged with its feed generation so file replacements and counter
/// resets always establish a discontinuity boundary during reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaggedEntry {
    pub generation: u64,
    pub entry: FeedEntry,
}

/// Accumulated present entries and consumer cursor for one PID's feed file.
/// Retains the newest `MAX_ENTRIES_PER_PID` presents so long runs stay aligned with the host ring's tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PidFeed {
    pub pid: u32,
    pub identity: Option<(u64, u64)>,
    pub generation: u64,
    pub resets: u64,
    pub next: u64,
    pub total_presents: u64,
    pub last_present_ns: Option<u64>,
    pub entries: VecDeque<TaggedEntry>,
}

/// Multi-PID collector retaining bounded present history and tracking dropped/torn entries.
#[derive(Debug, Default)]
pub struct FeedCollector {
    pub pids: BTreeMap<u32, PidFeed>,
    pub dropped: u64,
    pub resets: u64,
    pub total_retained: usize,
}

impl FeedCollector {
    /// Performs one lock-free ring drain using the caller-provided reader callbacks.
    ///
    /// Copies `[next .. w1)` (clamping to `w1 - ring_len` and counting skipped slots as `dropped`),
    /// re-reads `write_count` (`w2`), and discards any slot `n` where `n + ring_len <= w2`.
    pub fn drain_with(
        &mut self,
        expected_pid: u32,
        identity: Option<(u64, u64)>,
        header: &FeedHeader,
        scratch: &mut Vec<u8>,
        mut read_slots: impl FnMut(usize, &mut [u8]) -> bool,
        mut read_write_count: impl FnMut() -> Option<u64>,
    ) {
        if !validate_header(header, expected_pid) {
            return;
        }
        if !self.pids.contains_key(&expected_pid) && self.pids.len() >= MAX_FEED_PIDS {
            return;
        }
        let (start, count, generation) = {
            let feed = self.pids.entry(expected_pid).or_insert_with(|| PidFeed {
                pid: expected_pid,
                identity,
                generation: 0,
                resets: 0,
                next: 0,
                total_presents: 0,
                last_present_ns: None,
                entries: VecDeque::new(),
            });
            let w1 = header.write_count;
            let replaced_identity =
                identity.is_some() && feed.identity.is_some() && feed.identity != identity;
            let counter_reset = w1 < feed.next;
            if replaced_identity || counter_reset {
                feed.generation = feed.generation.saturating_add(1);
                feed.resets = feed.resets.saturating_add(1);
                self.resets = self.resets.saturating_add(1);
                feed.next = 0;
                feed.identity = identity;
            } else if feed.identity.is_none() {
                feed.identity = identity;
            }
            fence(Ordering::Acquire);
            let oldest_live = w1.saturating_sub(FEED_RING_LEN as u64);
            if feed.next < oldest_live {
                self.dropped = self.dropped.saturating_add(oldest_live - feed.next);
                feed.next = oldest_live;
            }
            let start = feed.next;
            let count = usize::try_from(w1 - start).unwrap_or(0);
            if count == 0 {
                return;
            }
            (start, count, feed.generation)
        };
        let w1 = header.write_count;

        let total_bytes = count * FEED_ENTRY_SIZE;
        if scratch.len() < total_bytes {
            scratch.resize(total_bytes, 0);
        }
        let first_slot = (start % FEED_RING_LEN as u64) as usize;
        let first_count = count.min(FEED_RING_LEN - first_slot);
        let first_bytes = first_count * FEED_ENTRY_SIZE;
        if !read_slots(first_slot, &mut scratch[..first_bytes]) {
            return;
        }
        let second_count = count - first_count;
        if second_count > 0 && !read_slots(0, &mut scratch[first_bytes..total_bytes]) {
            return;
        }

        fence(Ordering::Acquire);
        let Some(w2) = read_write_count() else {
            return;
        };
        if w2 < w1 {
            self.dropped = self.dropped.saturating_add(count as u64);
            if let Some(feed) = self.pids.get_mut(&expected_pid) {
                feed.generation = feed.generation.saturating_add(1);
                feed.resets = feed.resets.saturating_add(1);
                feed.next = 0;
            }
            self.resets = self.resets.saturating_add(1);
            return;
        }

        for offset_idx in 0..count {
            let n = start + offset_idx as u64;
            if w2.saturating_sub(n) >= FEED_RING_LEN as u64 {
                self.dropped = self.dropped.saturating_add(1);
                continue;
            }
            let base = offset_idx * FEED_ENTRY_SIZE;
            let Some(entry) = parse_entry(&scratch[base..base + FEED_ENTRY_SIZE])
                .filter(|entry| is_valid_entry(entry) && n.checked_add(1) == Some(entry.frame_no))
            else {
                self.dropped = self.dropped.saturating_add(1);
                continue;
            };
            let need_pid_evict = self.pids[&expected_pid].entries.len() >= MAX_ENTRIES_PER_PID;
            if need_pid_evict {
                if let Some(feed) = self.pids.get_mut(&expected_pid)
                    && feed.entries.pop_front().is_some()
                {
                    self.total_retained = self.total_retained.saturating_sub(1);
                    self.dropped = self.dropped.saturating_add(1);
                }
            } else if self.total_retained >= MAX_TOTAL_ENTRIES {
                let victim_pid = self
                    .pids
                    .iter()
                    .filter_map(|(&pid, f)| {
                        f.entries.front().map(|front| (front.entry.present_start_ns, pid))
                    })
                    .min()
                    .map(|(_, pid)| pid);
                if let Some(vpid) = victim_pid
                    && let Some(victim) = self.pids.get_mut(&vpid)
                    && victim.entries.pop_front().is_some()
                {
                    self.total_retained = self.total_retained.saturating_sub(1);
                    self.dropped = self.dropped.saturating_add(1);
                }
            }
            let feed = self.pids.get_mut(&expected_pid).expect("feed entry exists");
            feed.total_presents = feed.total_presents.saturating_add(1);
            feed.last_present_ns = Some(
                feed.last_present_ns.map_or(entry.present_start_ns, |prev| prev.max(entry.present_start_ns)),
            );
            feed.entries.push_back(TaggedEntry { generation, entry });
            self.total_retained += 1;
        }
        if let Some(feed) = self.pids.get_mut(&expected_pid) {
            feed.next = w1;
        }
    }

    /// Convenience helper for draining an in-memory feed image (used by unit tests).
    #[cfg(test)]
    pub fn drain_buffer(&mut self, expected_pid: u32, buf: &[u8]) -> bool {
        self.drain_buffer_with_identity(expected_pid, Some((1, u64::from(expected_pid))), buf)
    }

    /// Convenience helper for draining an in-memory feed image with an explicit `(dev, ino)` identity.
    #[cfg(test)]
    pub fn drain_buffer_with_identity(
        &mut self,
        expected_pid: u32,
        identity: Option<(u64, u64)>,
        buf: &[u8],
    ) -> bool {
        if buf.len() != FEED_TOTAL_SIZE {
            return false;
        }
        let Some(header) = parse_header(buf) else {
            return false;
        };
        if !validate_header(&header, expected_pid) {
            return false;
        }
        let mut scratch = Vec::new();
        self.drain_with(
            expected_pid,
            identity,
            &header,
            &mut scratch,
            |slot, dst| {
                let offset = FEED_HEADER_SIZE + slot * FEED_ENTRY_SIZE;
                let end = offset + dst.len();
                if end > buf.len() {
                    return false;
                }
                dst.copy_from_slice(&buf[offset..end]);
                true
            },
            || Some(read_u64(buf, WRITE_COUNT_OFFSET)),
        );
        true
    }
}

/// Scans `dir_fd` for `present-<pid>.bin` regular files without following symlinks and drains
/// newly written entries into `collector`.
#[cfg(target_os = "linux")]
pub fn poll_dir(collector: &mut FeedCollector, dir_fd: std::os::fd::BorrowedFd<'_>, scratch: &mut Vec<u8>) {
    use std::os::unix::fs::{FileExt, MetadataExt};

    let Ok(names) = crate::sys::read_dir_names_capped(dir_fd, MAX_DIR_ENTRIES) else {
        return;
    };
    for name in names {
        let Ok(name_str) = name.to_str() else {
            continue;
        };
        let Some(expected_pid) = parse_feed_filename(name_str) else {
            continue;
        };
        let Ok(file) = crate::sys::open_file_at(dir_fd, &name) else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() != FEED_TOTAL_SIZE as u64 {
            continue;
        }
        let mut hdr_buf = [0u8; FEED_HEADER_SIZE];
        if file.read_exact_at(&mut hdr_buf, 0).is_err() {
            continue;
        }
        let Some(header) = parse_header(&hdr_buf) else {
            continue;
        };
        let identity = Some((meta.dev(), meta.ino()));
        collector.drain_with(
            expected_pid,
            identity,
            &header,
            scratch,
            |slot, dst| {
                let offset = (FEED_HEADER_SIZE + slot * FEED_ENTRY_SIZE) as u64;
                file.read_exact_at(dst, offset).is_ok()
            },
            || {
                let mut wc = [0u8; 8];
                file.read_exact_at(&mut wc, WRITE_COUNT_OFFSET as u64).ok()?;
                Some(u64::from_le_bytes(wc))
            },
        );
    }
}

//! Guest-page buffers packed into a few dma-bufs of the same pages, so a space's submissions
//! list a few buffers in their place: see [`crate::AmdBackend::pack_guest_pages`].

use super::{SpaceVm, step};
use crate::memory::{self, GemHandle};
use crate::udmabuf::Udmabuf;
use guesthouse_backend::{FilePages, FileRange};
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::time::Instant;

/// How many loose guest-page buffers start a packing.
const PACK_LOOSE_MIN: usize = 8;
/// How many packs more than after the last packing start a merge of them all.
const PACKS_MAX: usize = 6;
/// udmabuf's default `list_limit`: the most ranges one of its dma-bufs may have.
const UDMABUF_RANGES_MAX: usize = 1024;

/// A file by its device and inode.
pub type FileKey = (u64, u64);

/// Which file a descriptor is open on.
pub fn file_identity(fd: BorrowedFd<'_>) -> Option<FileKey> {
    // SAFETY: fstat fills the zeroed struct for a descriptor that is open for the borrow.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } == 0).then_some((stat.st_dev, stat.st_ino))
}

impl SpaceVm {
    /// Packs the guest-page buffers taken in here, each a dma-buf of its own, into as few
    /// dma-bufs of the same pages as udmabuf allows, and moves their mappings onto them, so the list
    /// every submission names holds a few buffers in their place. `pages` has each such buffer's
    /// pages, by its handle on the first open.
    ///
    /// It waits for nothing: it is done only while nothing from here is on the card, and tried again
    /// at a later run otherwise. A new pack isn't on the card until a submission lists it, so a run
    /// already there could find its pages gone; the next submission lists it, and amdgpu puts it in
    /// place and writes its pages into the tables before that run starts.
    pub fn maybe_pack(
        &mut self,
        udmabuf: &mut Udmabuf,
        pages: &HashMap<GemHandle, (FileKey, Vec<FileRange>)>,
        files: &HashMap<FileKey, OwnedFd>,
    ) {
        if self.pack_failed {
            return;
        }
        self.pack_floor = (self.pack_floor.0.min(self.loose.len()), self.pack_floor.1.min(self.packs.len()));
        let merge = self.packs.len() > self.pack_floor.1 + PACKS_MAX;
        if self.loose.len() < self.pack_floor.0 + PACK_LOOSE_MIN && !merge {
            return;
        }
        if self.oldest_on_card().is_some() {
            return;
        }
        let started = Instant::now();
        let mut chosen: Vec<GemHandle> = self.loose.iter().copied().collect();
        if merge {
            chosen.extend(self.packed.keys().copied());
        }
        chosen.sort_unstable_by_key(|handle| handle.0);
        // One dma-buf is of one file: the guest's memory.
        let Some((key, first)) = chosen
            .iter()
            .find_map(|buffer| pages.get(buffer).and_then(|(key, _)| files.get(key).map(|fd| (*key, fd))))
        else {
            self.pack_floor = (self.loose.len(), self.packs.len());
            return;
        };
        chosen.retain(|buffer| {
            pages.get(buffer).is_some_and(|(of, ranges)| *of == key && ranges.len() <= UDMABUF_RANGES_MAX)
        });
        let mut chunks: Vec<Vec<GemHandle>> = Vec::new();
        let mut current = Vec::new();
        let mut ranges = 0;
        for buffer in chosen {
            let count = pages[&buffer].1.len();
            if ranges + count > UDMABUF_RANGES_MAX && !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
                ranges = 0;
            }
            current.push(buffer);
            ranges += count;
        }
        if !current.is_empty() {
            chunks.push(current);
        }
        let (mut moved, mut made, mut bytes) = (0, 0, 0u64);
        for chunk in chunks {
            if chunk.len() < 2 && !merge {
                continue;
            }
            match self.pack(udmabuf, first.as_fd(), &chunk, pages) {
                Ok((count, size)) => {
                    moved += count;
                    made += 1;
                    bytes += size;
                }
                Err(error) => {
                    log::warn!("packing guest pages failed, and isn't tried again in this space: {error}");
                    self.pack_failed = true;
                    break;
                }
            }
        }
        self.pack_floor = (self.loose.len(), self.packs.len());
        log::debug!(
            "packed {moved} guest-page buffers ({} MiB) into {made} dma-bufs{} in {:.1} ms; now {} packs of {} buffers, {} loose",
            bytes >> 20,
            if merge { ", merging the packs" } else { "" },
            started.elapsed().as_secs_f64() * 1e3,
            self.packs.len(),
            self.packed.len(),
            self.loose.len()
        );
    }

    /// Makes one pack of `chunk`'s pages from `file` and moves every mapping of them onto
    /// it. Returns how many buffers moved and the pack's size. A buffer whose mappings can't all move
    /// is put back as it was.
    fn pack(
        &mut self,
        udmabuf: &mut Udmabuf,
        file: BorrowedFd<'_>,
        chunk: &[GemHandle],
        pages: &HashMap<GemHandle, (FileKey, Vec<FileRange>)>,
    ) -> io::Result<(usize, u64)> {
        let mut ranges: Vec<FileRange> = Vec::new();
        let mut bases = Vec::with_capacity(chunk.len());
        let mut size = 0;
        for buffer in chunk {
            bases.push(size);
            for range in &pages[buffer].1 {
                ranges.push(*range);
                size += range.length;
            }
        }
        let shared = udmabuf
            .wrap(&FilePages { file, ranges })
            .ok_or_else(|| io::Error::other("udmabuf refused the pack"))?;
        let pack = memory::import(&self.file, &shared).map_err(|error| step("taking the pack in", error))?;
        self.packs.insert(pack, 0);
        let mut moved = 0;
        for (&buffer, base) in chunk.iter().zip(bases) {
            let Some(&(old, uses)) = self.books.taken_in.get(&buffer) else {
                continue;
            };
            let placed = self.books.placed_of(buffer);
            let old_base = self.packed.get(&buffer).copied().unwrap_or(0);
            let mut done = Vec::new();
            let mut failed = None;
            for &(address, offset, length) in &placed {
                let Some(&flags) = self.mapping_flags.get(&address) else {
                    failed = Some(io::Error::other(format!("no flags were kept for {address:#x}")));
                    break;
                };
                match memory::replace(&self.file, pack, address, base + offset, length, flags) {
                    Ok(()) => done.push((address, offset, length, flags)),
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            if let Some(error) = failed {
                for (address, offset, length, flags) in done {
                    let _ = memory::replace(&self.file, old, address, old_base + offset, length, flags);
                }
                log::warn!("a guest-page buffer stays out of its pack: {error}");
                continue;
            }
            self.books.taken_in.insert(buffer, (pack, uses));
            *self.packs.get_mut(&pack).expect("the pack was just noted") += uses;
            self.loose.remove(&buffer);
            self.packed.insert(buffer, base);
            if self.packs.contains_key(&old) {
                self.release_pack_uses(old, uses);
            } else {
                // The cached list holds a reference on the old buffer.
                self.lists.close(&self.file, old);
                memory::close(&self.file, old);
            }
            moved += 1;
        }
        if self.packs.get(&pack) == Some(&0) {
            self.packs.remove(&pack);
            memory::close(&self.file, pack);
        }
        self.lists.mark_stale();
        Ok((moved, size))
    }

    /// Notes that `uses` mappings of the pack `handle` are gone, and lets it go after the
    /// last.
    pub(super) fn release_pack_uses(&mut self, handle: GemHandle, uses: u32) {
        let Some(users) = self.packs.get_mut(&handle) else {
            return;
        };
        *users = users.saturating_sub(uses);
        if *users == 0 {
            self.packs.remove(&handle);
            self.lists.close(&self.file, handle);
            memory::close(&self.file, handle);
        }
    }
}

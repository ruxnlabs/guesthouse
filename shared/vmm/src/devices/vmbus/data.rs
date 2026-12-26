// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Data GPADLs live independently of a channel's rings. A transfer publishes
//! its descriptor only after the bytes it names are in the guest's buffer.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};

use super::gpadl::{Gpadl, PAGE, Ready, with_words};
use super::ring::{MAX_RANGES, Ring};
use super::{GpaRange, GuestMemory, VmbusChannelHandle, VmmError};

const TRANSFER_PAGES: u16 = 7;
const REQUEST_COMPLETION: u16 = 1;
const MAX_COPY: usize = PAGE * MAX_RANGES;

/// A reference to one registration. Keeping it doesn't keep any guest pages
/// alive, and reusing a GPADL number cannot revive it.
pub struct DataBuffer {
    handle: u32,
    list: Weak<Gpadl>,
    size: usize,
}

impl DataBuffer {
    pub fn size(&self) -> usize {
        self.size
    }
}

/// A single range of a guest-supplied transfer page set. The device owns the
/// association between the protocol's set ID and the GPADL.
pub struct Transfer<'a> {
    pub buffer: &'a DataBuffer,
    pub set: u16,
    pub offset: usize,
    pub bytes: &'a [u8],
    pub transaction_id: u64,
    pub payload: &'a [u8],
}

impl VmbusChannelHandle {
    pub fn data_buffer(&self, handle: u32) -> Result<DataBuffer, VmmError> {
        self.0.data_buffer(handle)
    }

    pub fn read_buffer(&self, buffer: &DataBuffer, offset: usize, dst: &mut [u8]) -> Result<(), VmmError> {
        self.0.read_buffer(buffer, offset, dst)
    }

    pub fn read_direct(&self, ranges: &[GpaRange], dst: &mut [u8]) -> Result<(), VmmError> {
        self.0.read_direct(ranges, dst)
    }

    pub fn send_transfer(&self, transfer: Transfer<'_>) -> Result<bool, VmmError> {
        self.0.send_transfer(transfer)
    }
}

pub(super) struct Buffers {
    ready: Ready,
    relid: u32,
    ring: u32,
}

impl Buffers {
    pub fn new(ready: Ready, relid: u32, ring: u32) -> Self {
        Self { ready, relid, ring }
    }

    pub fn lookup(&self, handle: u32) -> Result<DataBuffer, VmmError> {
        if handle == self.ring {
            return Err(VmmError::Denied);
        }
        let list = self.ready.get(self.relid, handle).ok_or(VmmError::NoDevice)?;
        // A page set must consist entirely of whole pages. Rounding a
        // partial GPADL outwards would expose bytes outside the grant.
        let size = list.ring_pages()? * PAGE;
        Ok(DataBuffer { handle, list: Arc::downgrade(&list), size })
    }

    fn access<T>(
        &self,
        buffer: &DataBuffer,
        offset: usize,
        len: usize,
        op: impl FnOnce(&Gpadl) -> Result<T, VmmError>,
    ) -> Result<T, VmmError> {
        if len == 0 || len > MAX_COPY || offset.checked_add(len).is_none_or(|end| end > buffer.size) {
            return Err(VmmError::Denied);
        }
        // GPADL_TEARDOWN must wait for this copy and any ring publication.
        let list = self.ready.get(self.relid, buffer.handle).ok_or(VmmError::NoDevice)?;
        let lent = list.lent.read().unwrap();
        if !*lent || buffer.handle == self.ring || !buffer.list.ptr_eq(&Arc::downgrade(&list)) {
            return Err(VmmError::Denied);
        }
        op(&list)
    }

    pub fn read(&self, buffer: &DataBuffer, mut offset: usize, mut dst: &mut [u8]) -> Result<(), VmmError> {
        self.access(buffer, offset, dst.len(), move |list| {
            while !dst.is_empty() {
                let count = dst.len().min(PAGE - offset % PAGE);
                read_span(&list.mem, list.at(offset)?, &mut dst[..count])?;
                offset += count;
                dst = &mut dst[count..];
            }
            Ok(())
        })
    }

    pub fn send(&self, ring: &Ring, t: Transfer<'_>) -> Result<Option<bool>, VmmError> {
        self.access(t.buffer, t.offset, t.bytes.len(), |list| {
            let mut range = [0; 16];
            range[..2].copy_from_slice(&t.set.to_le_bytes());
            range[4..8].copy_from_slice(&1u32.to_le_bytes());
            range[8..12].copy_from_slice(&(t.bytes.len() as u32).to_le_bytes());
            range[12..].copy_from_slice(&(t.offset as u32).to_le_bytes());
            ring.send_with(TRANSFER_PAGES, REQUEST_COMPLETION, t.transaction_id, &range, t.payload, || {
                let mut src = t.bytes;
                let mut offset = t.offset;
                while !src.is_empty() {
                    let count = src.len().min(PAGE - offset % PAGE);
                    write_span(&list.mem, list.at(offset)?, &src[..count])?;
                    offset += count;
                    src = &src[count..];
                }
                Ok(())
            })
        })
    }
}

/// Each decoded GPA-direct span fits within a single page. Revalidate under
/// the DMA guard because the guest can close SMRAM after posting the packet.
pub(super) fn read_direct(
    mem: &GuestMemory,
    ranges: &[GpaRange],
    mut dst: &mut [u8],
) -> Result<(), VmmError> {
    if ranges.len() > MAX_RANGES || dst.len() > MAX_COPY {
        return Err(VmmError::Denied);
    }
    for range in ranges {
        if range.len == 0 || range.len > (PAGE - range.base as usize % PAGE) as u64 {
            return Err(VmmError::Denied);
        }
        let (part, rest) = dst.split_at_mut_checked(range.len as usize).ok_or(VmmError::Denied)?;
        read_span(mem, range.base, part)?;
        dst = rest;
    }
    if !dst.is_empty() {
        return Err(VmmError::Denied);
    }
    Ok(())
}

// Data can start or end in the middle of a word shared with another
// channel's controls. Keep the same atomic width even for those edges.
// Each span lies in one page, so rounding stays within that page.
fn read_span(mem: &GuestMemory, gpa: u64, mut dst: &mut [u8]) -> Result<(), VmmError> {
    let skip = gpa as usize & 3;
    with_words(mem, gpa & !3, (skip + dst.len()).next_multiple_of(4), move |words| {
        let mut words = words.iter();
        if skip != 0 {
            let first = words.next().unwrap().load(Ordering::Relaxed).to_ne_bytes();
            let n = (4 - skip).min(dst.len());
            let (head, rest) = dst.split_at_mut(n);
            head.copy_from_slice(&first[skip..skip + n]);
            dst = rest;
        }
        let (body, tail) = dst.as_chunks_mut::<4>();
        for (out, word) in body.iter_mut().zip(words.by_ref()) {
            *out = word.load(Ordering::Relaxed).to_ne_bytes();
        }
        if !tail.is_empty() {
            let last = words.next().unwrap().load(Ordering::Relaxed).to_ne_bytes();
            tail.copy_from_slice(&last[..tail.len()]);
        }
    })
}

fn write_span(mem: &GuestMemory, gpa: u64, mut src: &[u8]) -> Result<(), VmmError> {
    let skip = gpa as usize & 3;
    with_words(mem, gpa & !3, (skip + src.len()).next_multiple_of(4), move |words| {
        let mut words = words.iter();
        if skip != 0 {
            let n = (4 - skip).min(src.len());
            update_edge(words.next().unwrap(), skip, &src[..n])?;
            src = &src[n..];
        }
        let (body, tail) = src.as_chunks::<4>();
        for (bytes, word) in body.iter().zip(words.by_ref()) {
            word.store(u32::from_ne_bytes(*bytes), Ordering::Relaxed);
        }
        if !tail.is_empty() {
            update_edge(words.next().unwrap(), 0, tail)?;
        }
        Ok(())
    })?
}

fn update_edge(word: &AtomicU32, skip: usize, bytes: &[u8]) -> Result<(), VmmError> {
    let old = word.load(Ordering::Relaxed);
    let mut new = old.to_ne_bytes();
    new[skip..skip + bytes.len()].copy_from_slice(bytes);
    // Never overwrite a racing update to a neighbouring byte or let a
    // guest that writes continuously keep us in a retry loop.
    word.compare_exchange(old, u32::from_ne_bytes(new), Ordering::Relaxed, Ordering::Relaxed)
        .map(|_| ())
        .map_err(|_| VmmError::Busy)
}

//! Decode messages: the one thing beyond a video command buffer that amdgpu reads with the CPU,
//! and the daemon's copy of it.
//!
//! On a card with more than one video instance, amdgpu looks at a run before it queues it on an
//! instance other than the first (VCN 4.0's `patch_cs_in_place`), as only the first decodes every
//! codec. For encode it reads the command buffer alone, which is already the daemon's copy (see
//! [`crate::video_ib`]). For decode it follows the message buffer the commands name by GPU address,
//! maps that buffer with the CPU, and if the message starts a session in a codec other than H.264,
//! HEVC or VP9, moves the work to the first instance. A guest's message lies in guest pages, which
//! amdgpu can't map, as with its command buffers.
//!
//! So the message of each decode command is copied too, into the same place of the daemon's buffer
//! as the commands, after them, and the copied commands are pointed at the copy. amdgpu then maps
//! only the daemon's own buffer, and the engine reads the same bytes the guest wrote. It is done on
//! every card, one instance or more, so the path a card with two takes is the one any card runs.
//! A message is a few hundred bytes to a few KiB of commands, read once per decoded frame, as the
//! command buffer itself is.
//!
//! The layouts are amdgpu's (`vcn_v4_0.c`) and Mesa's (`radeon_vcn_dec.h`): read, not run on a
//! card with two instances.

use crate::submit::Ib;
use crate::video_ib::{Copied, Refused, Scratch};
use std::io;

/// A parameter's ID that says which engine the commands after it are for.
const ENGINE_INFO: u32 = 0x3000_0001;
/// The engine type in an [`ENGINE_INFO`] that is decode.
const ENGINE_DECODE: u32 = 3;
/// From an [`ENGINE_INFO`], in dwords: its engine type, the ID of the parameter after it, the
/// decode buffer's flags, and the high and low halves of the message's address.
const TYPE_AT: usize = 2;
const NEXT_ID_AT: usize = 5;
const FLAGS_AT: usize = 6;
const HIGH_AT: usize = 7;
const LOW_AT: usize = 8;
/// The parameter that holds the decode buffer: the message's address and the others.
const DECODE_BUFFER: u32 = 1;
/// The decode buffer's flag that says the message's address is given.
const MESSAGE_GIVEN: u32 = 1;
/// The smallest parameter, in bytes: its length and ID. amdgpu stops at a length below it.
const SMALLEST_PARAMETER: u32 = 8;

/// A message's header, in dwords: its size, its whole length in bytes, how many buffers its index
/// names, and so on, six in all. Each index entry after it is four: the buffer's kind, its offset
/// from the message's start, its size, and a flag.
const HEADER_DWORDS: usize = 6;
const LENGTH_AT: usize = 1;
const BUFFERS_AT: usize = 2;
const ENTRY_DWORDS: usize = 4;
/// The least amdgpu reads of a message: four dwords.
const SMALLEST_MESSAGE: u32 = 16;
/// Where a message is placed, and how it is aligned: amdgpu wants a multiple of 8 bytes, and a
/// card's own driver gives a message a buffer of its own.
pub const MESSAGE_ALIGNMENT: u32 = 256;

/// The message amdgpu reads for one command buffer, `words`, if any: where its address's high half
/// is, in dwords from the buffer's start, and the address. The walk is amdgpu's: from the first
/// dword, each parameter's first dword is its length in bytes, until one is shorter than a
/// parameter can be. amdgpu stops at the first decode [`ENGINE_INFO`], and reads the message's
/// address from the dwords after it as Mesa lays them out. AMD's Windows driver puts a second decode
/// [`ENGINE_INFO`] in a buffer, with another parameter after it, which amdgpu never reads (seen on
/// Direct3D 11, an R9700). It writes a decode buffer after its first. A message is taken only where
/// one is there, as anything else at those dwords isn't an address.
pub fn decode_message(words: &[u32]) -> Option<(usize, u64)> {
    let mut at = 0usize;
    loop {
        let length = *words.get(at)?;
        if length < SMALLEST_PARAMETER {
            return None;
        }
        let here = at;
        at = at.checked_add(length as usize / 4)?;
        if words.get(here + 1) == Some(&ENGINE_INFO) && words.get(here + TYPE_AT) == Some(&ENGINE_DECODE) {
            if words.get(here + NEXT_ID_AT) != Some(&DECODE_BUFFER) {
                return None;
            }
            let (&flags, &high, &low) =
                (words.get(here + FLAGS_AT)?, words.get(here + HIGH_AT)?, words.get(here + LOW_AT)?);
            return (flags & MESSAGE_GIVEN != 0)
                .then(|| (here + HIGH_AT, (u64::from(high) << 32) | u64::from(low)));
        }
    }
}

/// How many bytes of a message to copy, from its first dwords as far as they were read: its whole
/// length, and further if its index names a buffer past that. `header` holds at least the first
/// four dwords; `index` the entries, if they were read. `None` for a length no buffer holds.
pub fn message_bytes(header: &[u32], index: &[u32]) -> Option<u32> {
    let mut bytes = (*header.get(LENGTH_AT)?).max(SMALLEST_MESSAGE);
    for entry in index.as_chunks::<ENTRY_DWORDS>().0 {
        let end = entry[1].checked_add(entry[2])?;
        bytes = bytes.max(end);
    }
    bytes.checked_next_multiple_of(4)
}

/// How many bytes of a message's index to read, given its first four dwords, if all of it lies
/// within `most` bytes.
fn index_bytes(header: &[u32; 4], most: u32) -> Option<u32> {
    let entries = header[BUFFERS_AT];
    let bytes = entries.checked_mul((ENTRY_DWORDS * 4) as u32)?.checked_add((HEADER_DWORDS * 4) as u32)?;
    (bytes <= most).then_some(bytes)
}

/// Copies a submission's video command buffers into `copied`, laid out for the daemon's buffer, and
/// then the message amdgpu reads for each of them, with the command pointed at the copy. `read`
/// fills in dwords from the guest's pages at a GPU address, or says it can't.
pub fn copy_video_commands(
    ibs: &[Ib],
    start_alignment: u32,
    copied: &mut Copied,
    mut read: impl FnMut(&Ib, &mut [u32]) -> Option<()>,
) -> io::Result<()> {
    copied.clear();
    for ib in ibs {
        let refused = |why: &str| {
            io::Error::other(format!("its commands at {:#x} for {:#x} bytes are {why}", ib.address, ib.bytes))
        };
        let room = copied.place(ib.bytes, start_alignment).map_err(|why| refused(why.0))?;
        read(ib, room).ok_or_else(|| refused("not in guest pages the daemon can read"))?;
    }
    let mut scratch = copied.take_scratch();
    let copied_messages = copy_messages(copied, &mut scratch, read);
    copied.give_back_scratch(scratch);
    copied_messages.map_err(io::Error::other)
}

/// Copies the message of each decode command in the command buffers placed in `copied`, and
/// points each command at its copy.
fn copy_messages(
    copied: &mut Copied,
    scratch: &mut Scratch,
    mut read: impl FnMut(&Ib, &mut [u32]) -> Option<()>,
) -> Result<(), String> {
    let Scratch { found, index } = scratch;
    found.clear();
    for buffer in copied.buffer_spans() {
        let words = &copied.words()[buffer.clone()];
        found.extend(decode_message(words).map(|(at, address)| (buffer.start + at, address)));
    }
    found.iter().try_for_each(|&(at, address)| {
        let refused = |why: &str| format!("its decode message at {address:#x} is {why}");
        let mut header = [0u32; 4];
        read(&Ib { address, bytes: SMALLEST_MESSAGE }, &mut header)
            .ok_or_else(|| refused("not in guest pages the daemon can read"))?;
        // The index is read where the message's own length holds it, as amdgpu checks it there.
        index.clear();
        let length = header[LENGTH_AT].min(Copied::most_bytes());
        if let Some(bytes) = index_bytes(&header, length) {
            index.resize(bytes as usize / 4, 0);
            read(&Ib { address, bytes }, index)
                .ok_or_else(|| refused("not in guest pages the daemon can read"))?;
        }
        let entries = index.get(HEADER_DWORDS..).unwrap_or_default();
        let bytes = message_bytes(&header, entries).ok_or_else(|| refused("longer than any buffer"))?;
        let (offset, room) =
            copied.place_data(bytes, MESSAGE_ALIGNMENT).map_err(|Refused(why)| refused(why))?;
        read(&Ib { address, bytes }, room)
            .ok_or_else(|| refused("not in guest pages the daemon can read"))?;
        copied.point(at, offset);
        Ok(())
    })
}

#[cfg(test)]
mod tests;

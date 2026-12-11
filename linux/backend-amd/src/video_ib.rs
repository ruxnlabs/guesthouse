//! The daemon's copy of a guest's video command buffers, which is what the card's video ring is
//! given to run.
//!
//! amdgpu maps a video command buffer with the CPU to read it before it queues the work, as it does
//! for no graphics, compute or copy work. It can only map a buffer whose pages it holds itself, and
//! a guest's command buffer is guest pages, brought in as a dma-buf where the host allows, which
//! has none for it to map. So a guest's video commands are never handed over where they lie: they
//! are copied into a buffer made on the card's own driver, and that one is run. What the commands
//! name by GPU address stays where it is, as the engine reads it through the space's page tables
//! like any other work.
//!
//! Each address space has a buffer of its own for the copy, as it has for its fence writers, so
//! one guest process's commands are never mapped where another's work could read them. Video runs
//! aren't waited for, so the buffer has [`SLOTS`] places of [`BYTES`] each, one for each run that
//! can be on the card at once. A run's place is written again only once the kernel says that run
//! has retired, as the card reads the commands for as long as it is on it.
//!
//! A place holds a run's decode messages too, after its commands, as amdgpu maps those with the
//! CPU on a card with two video instances: see [`crate::video_message`]. The copied commands are
//! pointed at them as they are written into a place, since each place is at its own address.

use crate::device::Mapping;
use crate::memory::{self, CpuAccess, DOMAIN_GTT, GemHandle, MapFlags, MemoryType};
use crate::submit::Ib;
use crate::{copy_ib, fence_ib};
use std::fs::File;
use std::io;
use std::ops::Range;

/// Where the buffer sits in a space: in the gap between the core's two ranges, where the guest can
/// never place anything, after the copy commands' buffer and before the fence writers.
pub const ADDRESS: u64 = 0x1_0008_0000;
/// Room for one submission's commands: one place in the buffer. A guest's driver has sent 4 KiB
/// at most.
pub const BYTES: usize = 0x1_0000;
/// How many video runs of one space can be on the card at once, each in a place of its own. An
/// encoder keeps a frame or two ahead.
pub const SLOTS: usize = 8;
/// The whole buffer.
const ALL_BYTES: usize = SLOTS * BYTES;

const _: () = {
    assert!(copy_ib::ADDRESS + copy_ib::BYTES as u64 <= ADDRESS);
    assert!(ADDRESS + ALL_BYTES as u64 <= fence_ib::ADDRESS);
};

/// Whether a command buffer lies inside the daemon's buffer in a space, where a guest can place
/// nothing. What the video ring is given must.
pub fn holds(ib: &Ib) -> bool {
    let end = ib.address.checked_add(u64::from(ib.bytes));
    ib.address >= ADDRESS && end.is_some_and(|end| end <= ADDRESS + ALL_BYTES as u64)
}

/// Where a place in the buffer starts, counted from the buffer's start.
fn slot_start(slot: usize) -> usize {
    debug_assert!(slot < SLOTS, "no such place");
    slot * BYTES
}

/// Why a command buffer can't be copied, for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub &'static str);

/// One submission's command buffers, laid one after another as they will sit in the daemon's
/// buffer, each starting where the video ring takes a command buffer's start.
#[derive(Debug, Default)]
pub struct Copied {
    words: Vec<u32>,
    runs: Vec<Ib>,
    /// Addresses in the commands to point at something placed after them: where the address's
    /// high half is, in dwords from the place's start, and what it is to point at, in bytes from
    /// the place's start. The low half follows the high.
    pointers: Vec<(usize, usize)>,
    /// Room [`crate::video_message`] keeps here between submissions.
    scratch: Scratch,
}

/// Room [`crate::video_message`] keeps between submissions: the decode commands it found, and a
/// message's index.
#[derive(Debug, Default)]
pub struct Scratch {
    pub found: Vec<(usize, u64)>,
    pub index: Vec<u32>,
}

impl Copied {
    /// Empties it for the next submission, keeping its room.
    pub fn clear(&mut self) {
        self.words.clear();
        self.runs.clear();
        self.pointers.clear();
    }

    /// Makes room for a command buffer of `bytes` bytes after those already placed, at the next
    /// multiple of `start_alignment` bytes, and returns its dwords to fill in. The dwords between
    /// two buffers are zero.
    pub fn place(&mut self, bytes: u32, start_alignment: u32) -> Result<&mut [u32], Refused> {
        let (start, _) = self.room(bytes, start_alignment)?;
        self.runs.push(Ib { address: ADDRESS + start as u64, bytes });
        Ok(&mut self.words[start / size_of::<u32>()..])
    }

    /// Makes room for `bytes` bytes that the commands point at, as [`Self::place`] does for a
    /// command buffer, and returns where they start in a place, in bytes, and their dwords. The
    /// commands are placed first.
    pub fn place_data(&mut self, bytes: u32, alignment: u32) -> Result<(usize, &mut [u32]), Refused> {
        let (start, end) = self.room(bytes, alignment)?;
        Ok((start, &mut self.words[start / size_of::<u32>()..end / size_of::<u32>()]))
    }

    /// The most bytes a place holds.
    pub const fn most_bytes() -> u32 {
        BYTES as u32
    }

    /// Has the address whose high half is dword `at` of the place point at `offset` bytes from
    /// the place's start, wherever the place is.
    pub fn point(&mut self, at: usize, offset: usize) {
        self.pointers.push((at, offset));
    }

    /// Each pointed address as the guest gave it, with what it now points at, in bytes from the
    /// place's start.
    pub fn messages(&self) -> impl Iterator<Item = (u64, usize)> + '_ {
        self.pointers.iter().map(|&(at, offset)| {
            let guest = (u64::from(self.words[at]) << 32) | u64::from(self.words[at + 1]);
            (guest, offset)
        })
    }

    /// Each command buffer's dwords, as indexes into [`Self::words`].
    pub fn buffer_spans(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let dword = size_of::<u32>();
        self.runs.iter().map(move |run| {
            let start = (run.address - ADDRESS) as usize / dword;
            start..start + run.bytes as usize / dword
        })
    }

    pub(crate) fn take_scratch(&mut self) -> Scratch {
        std::mem::take(&mut self.scratch)
    }

    pub(crate) fn give_back_scratch(&mut self, scratch: Scratch) {
        self.scratch = scratch;
    }

    /// The dwords to write over [`Self::words`] in place `slot`, so each pointer points into that
    /// place: where, in dwords from the place's start, and what.
    pub fn pointed(&self, slot: usize) -> impl Iterator<Item = (usize, u32)> + '_ {
        let base = ADDRESS + slot_start(slot) as u64;
        self.pointers.iter().flat_map(move |&(at, offset)| {
            let address = base + offset as u64;
            [(at, (address >> 32) as u32), (at + 1, address as u32)]
        })
    }

    /// Room for `bytes` bytes after what is placed, at a multiple of `alignment`: where it starts
    /// and ends in a place, in bytes.
    fn room(&mut self, bytes: u32, alignment: u32) -> Result<(usize, usize), Refused> {
        let dword = size_of::<u32>();
        let length = bytes as usize;
        if length == 0 || !length.is_multiple_of(dword) {
            return Err(Refused("not a whole number of dwords"));
        }
        // The card's own alignment is a multiple of a dword. One that isn't would be no card's.
        let alignment = (alignment as usize).max(dword).next_multiple_of(dword);
        let start = (self.words.len() * dword).next_multiple_of(alignment);
        if start + length > BYTES {
            return Err(Refused("more than the daemon's buffer holds"));
        }
        self.words.resize((start + length) / dword, 0);
        Ok((start, start + length))
    }

    /// Everything placed, from the buffer's start.
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    /// The command buffers as they are laid out in the buffer's first place: where each is in a
    /// space, and its length.
    #[cfg(test)]
    pub fn runs(&self) -> &[Ib] {
        &self.runs
    }

    /// The command buffers as the card is to run them from place `slot`.
    pub fn runs_in(&self, slot: usize) -> Vec<Ib> {
        let shift = slot_start(slot) as u64;
        self.runs.iter().map(|run| Ib { address: run.address + shift, bytes: run.bytes }).collect()
    }

    /// Each command buffer's dwords, in order.
    pub fn buffers(&self) -> impl Iterator<Item = &[u32]> {
        self.buffer_spans().map(|span| &self.words[span])
    }
}

/// One space's buffer for the copy, made on the space's own open and mapped there.
#[derive(Debug)]
pub struct VideoIb {
    handle: GemHandle,
    view: Mapping,
}

impl VideoIb {
    /// Makes the buffer and maps it at [`ADDRESS`], uncached, as the CPU writes its places again
    /// for later runs. The card is let write it too, though it is only known to read it: what the
    /// engine might write back into a decode message would then land in the copy, and not fault.
    pub fn make(file: &File, alignment: u64) -> io::Result<Self> {
        let size = (ALL_BYTES as u64).next_multiple_of(alignment.max(1));
        let handle = memory::create(file, size, alignment, DOMAIN_GTT, CpuAccess::Required)?;
        let flags =
            MapFlags { readable: true, writable: true, executable: true, memory_type: MemoryType::Uncached };
        let made = Mapping::of(file, handle, size as usize)
            .and_then(|view| memory::map(file, handle, ADDRESS, 0, size, flags).map(|()| view));
        match made {
            Ok(view) => Ok(Self { handle, view }),
            Err(error) => {
                memory::close(file, handle);
                Err(error)
            }
        }
    }

    /// The buffer's handle on the space's open, to name in a submission.
    pub fn handle(&self) -> GemHandle {
        self.handle
    }

    /// Writes a submission's commands, and what they point at, into place `slot`, which no run on
    /// the card may be reading, with the commands pointed into that place. They fit, as [`Copied`]
    /// takes no more than [`BYTES`].
    pub fn write(&mut self, slot: usize, copied: &Copied) {
        self.view.write_dwords_at(slot_start(slot), copied.words());
        for (at, word) in copied.pointed(slot) {
            self.view.write_dwords_at(slot_start(slot) + at * size_of::<u32>(), &[word]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What amdgpu says of its video ring: a command buffer starts on a multiple of 256 bytes.
    const START: u32 = 256;

    fn placed(copied: &mut Copied, words: &[u32]) {
        let room = copied.place(size_of_val(words) as u32, START).unwrap();
        room.copy_from_slice(words);
    }

    #[test]
    fn one_command_buffer_sits_at_the_start_of_the_daemons_buffer() {
        let mut copied = Copied::default();
        placed(&mut copied, &[0x10, 0x3000_0001, 3, 0x9c]);
        assert_eq!(copied.runs(), [Ib { address: ADDRESS, bytes: 16 }]);
        assert_eq!(copied.words(), [0x10, 0x3000_0001, 3, 0x9c]);
    }

    #[test]
    fn each_further_buffer_starts_where_the_ring_takes_a_start_with_zeros_between() {
        let mut copied = Copied::default();
        placed(&mut copied, &[1, 2, 3]);
        placed(&mut copied, &[4; 65]);
        placed(&mut copied, &[5]);
        let runs = [
            Ib { address: ADDRESS, bytes: 12 },
            Ib { address: ADDRESS + 256, bytes: 260 },
            Ib { address: ADDRESS + 768, bytes: 4 },
        ];
        assert_eq!(copied.runs(), runs);
        assert_eq!(copied.words().len(), 768 / 4 + 1);
        assert_eq!(copied.words()[..3], [1, 2, 3]);
        assert!(copied.words()[3..64].iter().all(|&word| word == 0));
        assert!(copied.words()[64 + 65..192].iter().all(|&word| word == 0));
        let buffers: Vec<&[u32]> = copied.buffers().collect();
        assert_eq!(buffers, [&[1, 2, 3][..], &[4; 65][..], &[5][..]]);
    }

    #[test]
    fn a_buffer_that_is_not_whole_dwords_or_holds_nothing_is_refused() {
        let mut copied = Copied::default();
        for bytes in [0, 1, 6, 4095] {
            assert_eq!(copied.place(bytes, START).err(), Some(Refused("not a whole number of dwords")));
        }
        assert!(copied.runs().is_empty() && copied.words().is_empty());
    }

    #[test]
    fn commands_past_the_daemons_buffer_are_refused_and_what_was_placed_stays() {
        let mut copied = Copied::default();
        assert_eq!(copied.place(BYTES as u32, START).map(|room| room.len()), Ok(BYTES / 4));
        let full = Refused("more than the daemon's buffer holds");
        assert_eq!(copied.place(4, START).err(), Some(full));
        assert_eq!(copied.place(u32::MAX - 3, START).err(), Some(full));
        assert_eq!(copied.runs().len(), 1);

        copied.clear();
        placed(&mut copied, &[7; 64]);
        assert_eq!(copied.place((BYTES - 256) as u32, START).map(|room| room.len()), Ok((BYTES - 256) / 4));
        assert_eq!(copied.place(4, START).err(), Some(full));
    }

    #[test]
    fn only_what_lies_inside_the_daemons_buffer_is_held_by_it() {
        let mut copied = Copied::default();
        placed(&mut copied, &[1; 3]);
        copied.place(BYTES as u32 - 256, START).unwrap();
        assert!(copied.runs().iter().all(holds), "every run a copy is laid out as");
        let end = ADDRESS + ALL_BYTES as u64;
        assert!(holds(&Ib { address: end - 4, bytes: 4 }));
        for outside in [
            Ib { address: ADDRESS - 4, bytes: 8 },
            Ib { address: end - 4, bytes: 8 },
            Ib { address: end, bytes: 4 },
            Ib { address: 0x4_2000_1000, bytes: 0x40 },
            Ib { address: u64::MAX, bytes: 4 },
        ] {
            assert!(!holds(&outside), "{outside:?}");
        }
    }

    #[test]
    fn each_place_lies_inside_the_buffer_and_a_copy_is_run_from_the_place_it_was_written_to() {
        let mut copied = Copied::default();
        placed(&mut copied, &[1; 3]);
        placed(&mut copied, &[2; 2]);
        assert_eq!(copied.runs_in(0), copied.runs());
        let last = copied.runs_in(SLOTS - 1);
        let base = ADDRESS + ((SLOTS - 1) * BYTES) as u64;
        assert_eq!(last, [Ib { address: base, bytes: 12 }, Ib { address: base + 256, bytes: 8 }]);
        assert!(last.iter().all(holds));
        // A full place in the last slot still ends inside the buffer, and one byte past it doesn't.
        assert!(holds(&Ib { address: base, bytes: BYTES as u32 }));
        assert!(!holds(&Ib { address: base, bytes: BYTES as u32 + 4 }));
    }

    #[test]
    fn clearing_starts_over_at_the_buffers_start() {
        let mut copied = Copied::default();
        placed(&mut copied, &[1; 100]);
        copied.clear();
        placed(&mut copied, &[2, 2]);
        assert_eq!(copied.runs(), [Ib { address: ADDRESS, bytes: 8 }]);
        assert_eq!(copied.words(), [2, 2]);
    }

    #[test]
    fn an_alignment_the_card_did_not_give_still_starts_buffers_on_whole_dwords() {
        let mut copied = Copied::default();
        copied.place(4, 0).unwrap();
        copied.place(4, 0).unwrap();
        copied.place(4, 6).unwrap();
        let starts: Vec<u64> = copied.runs().iter().map(|run| run.address - ADDRESS).collect();
        assert_eq!(starts, [0, 4, 8]);
    }
}

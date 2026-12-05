//! A disk of its own made around some partitions of a host's drive, so a guest can start the
//! system installed on them while the host keeps using the drive's other partitions. Each
//! partition keeps its place, its type and its GUID, as a guest's boot loader or kernel may look
//! for it by any of them; the disk gets a GPT written for it and a GUID of its own, and ends soon
//! after its last partition. Nothing outside the partitions is the drive's: the table is made
//! here, every other block reads as zeros, and a write to anything but a partition is refused, so
//! the drive's other partitions can't be reached through this disk at all.

mod device;
mod gpt;

pub use device::{DeviceError, LayoutDevice, PartIo};
pub use gpt::{ENTRIES, ENTRY_SIZE};

use gpt::Places;

/// The disk ends at a whole number of these past its last partition and the backup table, as
/// partitioning tools align.
const ALIGNMENT_BYTES: u64 = 1 << 20;

/// One of the drive's partitions, as the made disk shows it, at the same block as on the drive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// Its first block.
    pub start: u64,
    pub blocks: u64,
    /// Its type and its own GUID, as a GPT stores them.
    pub type_guid: [u8; 16],
    pub guid: [u8; 16],
    pub attributes: u64,
    pub name: String,
}

impl Partition {
    /// Its last block.
    pub fn end(&self) -> u64 {
        self.start + self.blocks - 1
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LayoutError {
    BlockSize(u32),
    NoPartitions,
    TooMany(usize),
    Empty(usize),
    /// The partition starts where the disk's own table goes.
    TooEarly {
        index: usize,
        first_usable: u64,
    },
    Overlap(usize, usize),
}

impl std::fmt::Display for LayoutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LayoutError::BlockSize(size) => write!(f, "a block of {size} bytes isn't a disk's"),
            LayoutError::NoPartitions => write!(f, "no partitions were chosen"),
            LayoutError::TooMany(count) => {
                write!(f, "{count} partitions are more than a GPT holds ({ENTRIES})")
            }
            LayoutError::Empty(index) => write!(f, "partition {} has no blocks", index + 1),
            LayoutError::TooEarly { index, first_usable } => {
                write!(f, "partition {} starts before block {first_usable}, where the table ends", index + 1)
            }
            LayoutError::Overlap(a, b) => write!(f, "partitions {} and {} overlap", a + 1, b + 1),
        }
    }
}

impl std::error::Error for LayoutError {}

/// Where a run of the disk's blocks comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The made table at the disk's start, from this block of it.
    Head(u64),
    /// The backup table and header at the disk's end, from this block of them.
    Tail(u64),
    /// A partition, by its place in the list, from this block of it.
    Part { index: usize, block: u64 },
    /// Between partitions, or after the last one: zeros.
    Gap,
}

/// A run of blocks from one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Piece {
    pub source: Source,
    pub blocks: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    places: Places,
    partitions: Vec<Partition>,
    head: Vec<u8>,
    tail: Vec<u8>,
}

impl Layout {
    /// The disk around `partitions`, with blocks of `block_size` bytes as the drive's, and
    /// `disk_guid` as its own GUID, which should be new so no host takes it for the drive.
    pub fn new(
        block_size: u32,
        disk_guid: [u8; 16],
        partitions: Vec<Partition>,
    ) -> Result<Layout, LayoutError> {
        if block_size < 512 || !block_size.is_power_of_two() {
            return Err(LayoutError::BlockSize(block_size));
        }
        if partitions.is_empty() {
            return Err(LayoutError::NoPartitions);
        }
        if partitions.len() > ENTRIES {
            return Err(LayoutError::TooMany(partitions.len()));
        }
        let first_usable = 2 + gpt::table_blocks(block_size);
        for (index, partition) in partitions.iter().enumerate() {
            if partition.blocks == 0 {
                return Err(LayoutError::Empty(index));
            }
            if partition.start < first_usable {
                return Err(LayoutError::TooEarly { index, first_usable });
            }
        }
        let mut order: Vec<usize> = (0..partitions.len()).collect();
        order.sort_by_key(|&index| partitions[index].start);
        for pair in order.windows(2) {
            if partitions[pair[1]].start <= partitions[pair[0]].end() {
                return Err(LayoutError::Overlap(pair[0], pair[1]));
            }
        }
        let last_end = partitions.iter().map(Partition::end).max().unwrap_or(0);
        let align = (ALIGNMENT_BYTES / block_size as u64).max(1);
        let blocks = (last_end + 2 + gpt::table_blocks(block_size)).div_ceil(align) * align;
        let places = Places { block_size, blocks };
        let table = gpt::table(&partitions);
        let table_crc = crc32fast::hash(&table);
        let mut head = gpt::protective_mbr(places);
        head.extend(gpt::header(places, &disk_guid, table_crc, true));
        head.extend(&table);
        head.resize((places.first_usable() * block_size as u64) as usize, 0);
        let mut tail = table;
        tail.resize((places.table_blocks() * block_size as u64) as usize, 0);
        tail.extend(gpt::header(places, &disk_guid, table_crc, false));
        Ok(Layout { places, partitions, head, tail })
    }

    pub fn block_size(&self) -> u32 {
        self.places.block_size
    }

    /// How many blocks the disk has.
    pub fn blocks(&self) -> u64 {
        self.places.blocks
    }

    pub fn partitions(&self) -> &[Partition] {
        &self.partitions
    }

    /// The made blocks at the disk's start: the MBR, the primary header and the table.
    pub fn head(&self) -> &[u8] {
        &self.head
    }

    /// The made blocks at the disk's end: the backup table, then the backup header.
    pub fn tail(&self) -> &[u8] {
        &self.tail
    }

    /// Where each of `count` blocks from `lba` comes from, in runs, or `None` if any is past the
    /// disk's end.
    pub fn pieces(&self, lba: u64, count: u64) -> Option<Vec<Piece>> {
        let end = lba.checked_add(count)?;
        if end > self.places.blocks {
            return None;
        }
        let head_end = self.places.first_usable();
        let tail_start = self.places.backup_table();
        let mut pieces = Vec::new();
        let mut at = lba;
        while at < end {
            let (source, until) = if at < head_end {
                (Source::Head(at), head_end)
            } else if at >= tail_start {
                (Source::Tail(at - tail_start), self.places.blocks)
            } else if let Some((index, partition)) =
                self.partitions.iter().enumerate().find(|(_, part)| part.start <= at && at <= part.end())
            {
                (Source::Part { index, block: at - partition.start }, partition.end() + 1)
            } else {
                let next = self.partitions.iter().map(|part| part.start).filter(|&start| start > at).min();
                (Source::Gap, next.unwrap_or(tail_start).min(tail_start))
            };
            let blocks = until.min(end) - at;
            pieces.push(Piece { source, blocks });
            at += blocks;
        }
        Some(pieces)
    }
}

#[cfg(test)]
mod tests;

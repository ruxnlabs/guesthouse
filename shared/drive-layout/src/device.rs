//! The made disk read and written by block: the table from the layout, each partition from the
//! drive, zeros between them. It shows nothing, and takes no write, until it's told to show the
//! disk, so the host that serves it can first set it aside without finding anything on it.

use crate::{Layout, Piece, Source};
use std::sync::atomic::{AtomicBool, Ordering};

/// The drive's partitions, read and written in place: `offset` is in bytes from the partition's
/// start, and every offset and length is a whole number of blocks.
pub trait PartIo {
    fn read(&self, index: usize, offset: u64, buffer: &mut [u8]) -> std::io::Result<()>;
    fn write(&self, index: usize, offset: u64, buffer: &[u8]) -> std::io::Result<()>;
    /// Makes what was written stay through a power cut.
    fn flush(&self) -> std::io::Result<()>;
}

#[derive(Debug)]
pub enum DeviceError {
    /// A block past the disk's end, or a length that isn't whole blocks.
    OutOfRange,
    /// A write to a block that isn't a partition's, or any write before the disk is shown.
    Refused,
    Io(std::io::Error),
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceError::OutOfRange => write!(f, "past the disk's end"),
            DeviceError::Refused => write!(f, "only the partitions can be written"),
            DeviceError::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DeviceError {}

pub struct LayoutDevice<P> {
    layout: Layout,
    parts: P,
    shown: AtomicBool,
}

impl<P: PartIo> LayoutDevice<P> {
    /// The disk `layout` makes, over `parts`, blank until [`show`](Self::show).
    pub fn new(layout: Layout, parts: P) -> LayoutDevice<P> {
        LayoutDevice { layout, parts, shown: AtomicBool::new(false) }
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn parts(&self) -> &P {
        &self.parts
    }

    /// From now on the disk reads as made, and its partitions take writes.
    pub fn show(&self) {
        self.shown.store(true, Ordering::Release);
    }

    pub fn shown(&self) -> bool {
        self.shown.load(Ordering::Acquire)
    }

    fn pieces(&self, lba: u64, length: usize) -> Result<Vec<Piece>, DeviceError> {
        let block = self.layout.block_size() as usize;
        if !length.is_multiple_of(block) {
            return Err(DeviceError::OutOfRange);
        }
        self.layout.pieces(lba, (length / block) as u64).ok_or(DeviceError::OutOfRange)
    }

    /// Fills `buffer`, a whole number of blocks, from block `lba`.
    pub fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), DeviceError> {
        let pieces = self.pieces(lba, buffer.len())?;
        if !self.shown() {
            buffer.fill(0);
            return Ok(());
        }
        let block = self.layout.block_size() as u64;
        let mut rest = buffer;
        for piece in pieces {
            let (here, after) = rest.split_at_mut((piece.blocks * block) as usize);
            match piece.source {
                Source::Head(from) => copy_from(self.layout.head(), from * block, here),
                Source::Tail(from) => copy_from(self.layout.tail(), from * block, here),
                Source::Part { index, block: from } => {
                    self.parts.read(index, from * block, here).map_err(DeviceError::Io)?
                }
                Source::Gap => here.fill(0),
            }
            rest = after;
        }
        Ok(())
    }

    /// Writes `buffer`, a whole number of blocks, from block `lba`: all of it or, if any block
    /// isn't a partition's, none of it.
    pub fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), DeviceError> {
        let pieces = self.pieces(lba, buffer.len())?;
        if !self.shown() || pieces.iter().any(|piece| !matches!(piece.source, Source::Part { .. })) {
            return Err(DeviceError::Refused);
        }
        let block = self.layout.block_size() as u64;
        let mut rest = buffer;
        for piece in pieces {
            let (here, after) = rest.split_at((piece.blocks * block) as usize);
            if let Source::Part { index, block: from } = piece.source {
                self.parts.write(index, from * block, here).map_err(DeviceError::Io)?;
            }
            rest = after;
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<(), DeviceError> {
        self.parts.flush().map_err(DeviceError::Io)
    }
}

fn copy_from(made: &[u8], offset: u64, into: &mut [u8]) {
    let offset = offset as usize;
    into.copy_from_slice(&made[offset..offset + into.len()]);
}

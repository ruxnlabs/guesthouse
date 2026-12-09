//! A set of GPU address ranges, kept as whole pieces that neither touch nor overlap.
//!
//! The core and the backends both keep one for each space's ranges in the zero state, where reads
//! give zero and writes are dropped: a tiled resource's tiles with no memory bound.

use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddressRanges {
    /// By start: where each piece ends.
    pieces: BTreeMap<u64, u64>,
}

/// The end of a range, held inside 64 bits.
fn end_of(address: u64, length: u64) -> u64 {
    address.saturating_add(length)
}

impl AddressRanges {
    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Every piece, as (start, end), lowest first.
    pub fn pieces(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.pieces.iter().map(|(&start, &end)| (start, end))
    }

    /// The parts of `length` bytes from `address` that are in the set, as (start, end).
    pub fn within(&self, address: u64, length: u64) -> Vec<(u64, u64)> {
        let end = end_of(address, length);
        if length == 0 {
            return Vec::new();
        }
        let before = self.pieces.range(..address).next_back().filter(|&(_, &piece_end)| piece_end > address);
        let inside = self.pieces.range(address..end);
        before
            .into_iter()
            .chain(inside)
            .map(|(&start, &piece_end)| (start.max(address), piece_end.min(end)))
            .collect()
    }

    /// Whether any byte of the range is in the set.
    pub fn overlaps(&self, address: u64, length: u64) -> bool {
        !self.within(address, length).is_empty()
    }

    /// Where the piece holding `address` ends, if one does.
    pub fn end_at(&self, address: u64) -> Option<u64> {
        let (_, &end) = self.pieces.range(..=address).next_back()?;
        (end > address).then_some(end)
    }

    /// Adds a range, joining it with any piece it touches.
    pub fn insert(&mut self, address: u64, length: u64) {
        if length == 0 {
            return;
        }
        let mut start = address;
        let mut end = end_of(address, length);
        // A piece that ends where this starts, or inside it, joins it.
        if let Some((&before, &before_end)) = self.pieces.range(..=start).next_back()
            && before_end >= start
        {
            start = before;
            end = end.max(before_end);
        }
        let joined: Vec<(u64, u64)> =
            self.pieces.range(start..=end).map(|(&piece, &piece_end)| (piece, piece_end)).collect();
        for (piece, piece_end) in joined {
            self.pieces.remove(&piece);
            end = end.max(piece_end);
        }
        self.pieces.insert(start, end);
    }

    /// Takes a range out, cutting the pieces at its edges. Returns what was taken, as (start, end).
    pub fn remove(&mut self, address: u64, length: u64) -> Vec<(u64, u64)> {
        let taken = self.within(address, length);
        let end = end_of(address, length);
        for &(start, _) in &taken {
            let piece = match self.pieces.range(..=start).next_back() {
                Some((&piece, _)) => piece,
                None => continue,
            };
            let piece_end = self.pieces.remove(&piece).expect("just found");
            if piece < address {
                self.pieces.insert(piece, address);
            }
            if piece_end > end {
                self.pieces.insert(end, piece_end);
            }
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(ranges: &AddressRanges) -> Vec<(u64, u64)> {
        ranges.pieces().collect()
    }

    #[test]
    fn touching_ranges_join() {
        let mut ranges = AddressRanges::default();
        ranges.insert(0x1000, 0x1000);
        ranges.insert(0x3000, 0x1000);
        ranges.insert(0x2000, 0x1000);
        assert_eq!(all(&ranges), [(0x1000, 0x4000)]);
        ranges.insert(0x800, 0x4000);
        assert_eq!(all(&ranges), [(0x800, 0x4800)]);
    }

    #[test]
    fn removing_the_middle_leaves_both_ends() {
        let mut ranges = AddressRanges::default();
        ranges.insert(0x10_0000, 0xc_0000);
        let taken = ranges.remove(0x13_0000, 0x1_0000);
        assert_eq!(taken, [(0x13_0000, 0x14_0000)]);
        assert_eq!(all(&ranges), [(0x10_0000, 0x13_0000), (0x14_0000, 0x1c_0000)]);
        assert_eq!(ranges.end_at(0x13_0000), None);
        assert_eq!(ranges.end_at(0x14_0000), Some(0x1c_0000));
    }

    #[test]
    fn a_removal_across_pieces_takes_only_what_is_there() {
        let mut ranges = AddressRanges::default();
        ranges.insert(0x1000, 0x1000);
        ranges.insert(0x4000, 0x2000);
        let taken = ranges.remove(0x1800, 0x3800);
        assert_eq!(taken, [(0x1800, 0x2000), (0x4000, 0x5000)]);
        assert_eq!(all(&ranges), [(0x1000, 0x1800), (0x5000, 0x6000)]);
        assert!(!ranges.overlaps(0x2000, 0x2000));
        assert!(ranges.overlaps(0x5fff, 1));
    }

    #[test]
    fn empty_ranges_change_nothing() {
        let mut ranges = AddressRanges::default();
        ranges.insert(0x1000, 0);
        assert!(ranges.is_empty());
        ranges.insert(0x1000, 0x1000);
        assert!(ranges.remove(0x1000, 0).is_empty());
        assert!(ranges.within(0x1000, 0).is_empty());
    }
}

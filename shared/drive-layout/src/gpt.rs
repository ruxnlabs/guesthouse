//! The GPT written for the disk: the protective MBR, the primary header and table at its start,
//! and the backup table and header at its end, as UEFI's specification lays them out.

use crate::Partition;

/// How many entries the table has room for, which every partitioning tool writes.
pub const ENTRIES: usize = 128;
/// The size of one entry.
pub const ENTRY_SIZE: usize = 128;
const HEADER_SIZE: usize = 92;
const SIGNATURE: &[u8; 8] = b"EFI PART";
const REVISION: u32 = 0x0001_0000;
/// The MBR partition type that says the disk is GPT.
const PROTECTIVE_TYPE: u8 = 0xEE;
/// How many UTF-16 units a partition's name has room for.
const NAME_UNITS: usize = 36;

/// How many blocks the table takes.
pub fn table_blocks(block_size: u32) -> u64 {
    (ENTRIES * ENTRY_SIZE).div_ceil(block_size as usize) as u64
}

/// Where the table and the headers are, for a disk of `blocks` blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Places {
    pub block_size: u32,
    pub blocks: u64,
}

impl Places {
    pub fn table_blocks(&self) -> u64 {
        table_blocks(self.block_size)
    }

    pub fn last(&self) -> u64 {
        self.blocks - 1
    }

    /// The first block a partition may start at.
    pub fn first_usable(&self) -> u64 {
        2 + self.table_blocks()
    }

    /// The last block a partition may end at.
    pub fn last_usable(&self) -> u64 {
        self.last() - 1 - self.table_blocks()
    }

    /// Where the backup table starts.
    pub fn backup_table(&self) -> u64 {
        self.last() - self.table_blocks()
    }
}

/// The partition table's entries, in the order given, the rest empty.
pub fn table(partitions: &[Partition]) -> Vec<u8> {
    let mut table = vec![0u8; ENTRIES * ENTRY_SIZE];
    for (entry, partition) in table.as_chunks_mut::<ENTRY_SIZE>().0.iter_mut().zip(partitions) {
        entry[0..16].copy_from_slice(&partition.type_guid);
        entry[16..32].copy_from_slice(&partition.guid);
        entry[32..40].copy_from_slice(&partition.start.to_le_bytes());
        entry[40..48].copy_from_slice(&partition.end().to_le_bytes());
        entry[48..56].copy_from_slice(&partition.attributes.to_le_bytes());
        let places = entry[56..].as_chunks_mut::<2>().0;
        for (unit, place) in partition.name.encode_utf16().take(NAME_UNITS).zip(places) {
            place.copy_from_slice(&unit.to_le_bytes());
        }
    }
    table
}

/// One of the two headers: the primary one at block 1 when `primary`, else the backup at the end.
pub fn header(places: Places, disk_guid: &[u8; 16], table_crc: u32, primary: bool) -> Vec<u8> {
    let (mine, other, table_at) =
        if primary { (1, places.last(), 2) } else { (places.last(), 1, places.backup_table()) };
    let mut header = vec![0u8; places.block_size as usize];
    header[0..8].copy_from_slice(SIGNATURE);
    header[8..12].copy_from_slice(&REVISION.to_le_bytes());
    header[12..16].copy_from_slice(&(HEADER_SIZE as u32).to_le_bytes());
    // 16..20 is the header's CRC, reckoned with it zero, and 20..24 is reserved.
    header[24..32].copy_from_slice(&mine.to_le_bytes());
    header[32..40].copy_from_slice(&other.to_le_bytes());
    header[40..48].copy_from_slice(&places.first_usable().to_le_bytes());
    header[48..56].copy_from_slice(&places.last_usable().to_le_bytes());
    header[56..72].copy_from_slice(disk_guid);
    header[72..80].copy_from_slice(&table_at.to_le_bytes());
    header[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
    header[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
    header[88..92].copy_from_slice(&table_crc.to_le_bytes());
    let crc = crc32fast::hash(&header[..HEADER_SIZE]);
    header[16..20].copy_from_slice(&crc.to_le_bytes());
    header
}

/// Block 0: an MBR with one partition of type EE over the whole disk, so tools that know only
/// MBR leave it alone.
pub fn protective_mbr(places: Places) -> Vec<u8> {
    let mut mbr = vec![0u8; places.block_size as usize];
    let entry = &mut mbr[446..462];
    // Its start in cylinders, heads and sectors: sector 2, the block after this one.
    entry[1..4].copy_from_slice(&[0x00, 0x02, 0x00]);
    entry[4] = PROTECTIVE_TYPE;
    entry[5..8].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    entry[8..12].copy_from_slice(&1u32.to_le_bytes());
    let size = u32::try_from(places.blocks - 1).unwrap_or(u32::MAX);
    entry[12..16].copy_from_slice(&size.to_le_bytes());
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

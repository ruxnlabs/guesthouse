use super::*;
use std::sync::Mutex;

const ESP_TYPE: [u8; 16] =
    [0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b];
const LINUX_ROOT_TYPE: [u8; 16] =
    [0xe3, 0xbc, 0x68, 0x4f, 0xcd, 0xe8, 0xb1, 0x4d, 0x96, 0xe7, 0xfb, 0xca, 0xf9, 0x84, 0xb7, 0x09];
const DISK_GUID: [u8; 16] = [7; 16];

fn part(start: u64, blocks: u64, type_guid: [u8; 16], fill: u8, name: &str) -> Partition {
    Partition { start, blocks, type_guid, guid: [fill; 16], attributes: 0, name: name.into() }
}

/// An EFI partition and a Linux root as on a 2 TB drive with 512-byte blocks, whose third
/// partition the host keeps.
fn drive_like() -> Vec<Partition> {
    vec![
        part(2048, 2_097_152, ESP_TYPE, 1, "EFI system partition"),
        part(2_099_200, 1_856_929_792, LINUX_ROOT_TYPE, 2, "root"),
    ]
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

/// Checks a header as a reader of GPTs does, and gives its own block, the other's, and its table's.
fn check_header(header: &[u8], table: &[u8]) -> (u64, u64, u64) {
    assert_eq!(&header[0..8], b"EFI PART");
    let size = u32_at(header, 12) as usize;
    assert_eq!(size, 92);
    let mut zeroed = header[..size].to_vec();
    zeroed[16..20].fill(0);
    assert_eq!(u32_at(header, 16), crc32fast::hash(&zeroed), "header CRC");
    assert_eq!(u32_at(header, 88), crc32fast::hash(table), "table CRC");
    assert_eq!(&header[56..72], &DISK_GUID);
    (u64_at(header, 24), u64_at(header, 32), u64_at(header, 72))
}

#[test]
fn the_table_is_one_a_gpt_reader_takes_at_both_ends() {
    let layout = Layout::new(512, DISK_GUID, drive_like()).unwrap();
    let head = layout.head();
    assert_eq!(head.len(), 34 * 512);
    assert_eq!(&head[510..512], &[0x55, 0xAA]);
    assert_eq!(head[446 + 4], 0xEE);
    let table = &head[1024..1024 + ENTRIES * ENTRY_SIZE];
    let (mine, other, table_at) = check_header(&head[512..1024], table);
    assert_eq!((mine, other, table_at), (1, layout.blocks() - 1, 2));
    assert_eq!(u64_at(&head[512..], 40), 34);
    assert_eq!(u64_at(&head[512..], 48), layout.blocks() - 34);

    let tail = layout.tail();
    assert_eq!(tail.len(), 33 * 512);
    let (mine, other, table_at) = check_header(&tail[32 * 512..], &tail[..ENTRIES * ENTRY_SIZE]);
    assert_eq!((mine, other, table_at), (layout.blocks() - 1, 1, layout.blocks() - 33));
}

#[test]
fn each_partition_keeps_its_place_type_and_guid() {
    let layout = Layout::new(512, DISK_GUID, drive_like()).unwrap();
    let entries = &layout.head()[1024..];
    for (entry, partition) in entries.as_chunks::<ENTRY_SIZE>().0.iter().zip(drive_like()) {
        assert_eq!(&entry[0..16], &partition.type_guid);
        assert_eq!(&entry[16..32], &partition.guid);
        assert_eq!(u64_at(entry, 32), partition.start);
        assert_eq!(u64_at(entry, 40), partition.end());
    }
    let name: Vec<u16> = entries[ENTRY_SIZE + 56..ENTRY_SIZE + 64]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|unit| u16::from_le_bytes(*unit))
        .collect();
    assert_eq!(String::from_utf16(&name).unwrap(), "root");
    assert!(entries[2 * ENTRY_SIZE..].iter().all(|&byte| byte == 0));
}

#[test]
fn the_disk_ends_aligned_soon_after_its_last_partition() {
    let layout = Layout::new(512, DISK_GUID, drive_like()).unwrap();
    let last_end = drive_like()[1].end();
    assert_eq!(layout.blocks() % 2048, 0);
    assert!(layout.blocks() >= last_end + 1 + 33);
    assert!(layout.blocks() < last_end + 1 + 33 + 2048);
}

#[test]
fn four_kilobyte_blocks_have_a_shorter_table() {
    let parts = vec![part(256, 1000, ESP_TYPE, 1, "esp")];
    let layout = Layout::new(4096, DISK_GUID, parts).unwrap();
    assert_eq!(layout.head().len(), 6 * 4096);
    assert_eq!(layout.tail().len(), 5 * 4096);
    assert_eq!(layout.blocks() % 256, 0);
}

#[test]
fn bad_lists_are_refused() {
    let early = vec![part(10, 100, ESP_TYPE, 1, "a")];
    assert!(matches!(Layout::new(512, DISK_GUID, early), Err(LayoutError::TooEarly { index: 0, .. })));
    let overlap = vec![part(2048, 100, ESP_TYPE, 1, "a"), part(2100, 100, ESP_TYPE, 2, "b")];
    assert_eq!(Layout::new(512, DISK_GUID, overlap), Err(LayoutError::Overlap(0, 1)));
    let empty = vec![part(2048, 0, ESP_TYPE, 1, "a")];
    assert_eq!(Layout::new(512, DISK_GUID, empty), Err(LayoutError::Empty(0)));
    assert_eq!(Layout::new(512, DISK_GUID, vec![]), Err(LayoutError::NoPartitions));
    assert_eq!(Layout::new(1000, DISK_GUID, drive_like()), Err(LayoutError::BlockSize(1000)));
}

#[test]
fn pieces_split_at_each_boundary() {
    let parts = vec![part(2048, 100, ESP_TYPE, 1, "a"), part(4096, 100, LINUX_ROOT_TYPE, 2, "b")];
    let layout = Layout::new(512, DISK_GUID, parts).unwrap();
    let pieces = layout.pieces(30, 2048 + 100 + 10 - 30).unwrap();
    assert_eq!(
        pieces,
        vec![
            Piece { source: Source::Head(30), blocks: 4 },
            Piece { source: Source::Gap, blocks: 2048 - 34 },
            Piece { source: Source::Part { index: 0, block: 0 }, blocks: 100 },
            Piece { source: Source::Gap, blocks: 10 },
        ]
    );
    let end = layout.blocks();
    let pieces = layout.pieces(4190, end - 4190).unwrap();
    assert_eq!(pieces[0], Piece { source: Source::Part { index: 1, block: 94 }, blocks: 6 });
    assert_eq!(pieces[1].source, Source::Gap);
    assert_eq!(*pieces.last().unwrap(), Piece { source: Source::Tail(0), blocks: 33 });
    assert_eq!(layout.pieces(end - 1, 2), None);
    assert_eq!(layout.pieces(u64::MAX, 2), None);
}

/// Two partitions in memory, which count their flushes.
struct Memory {
    parts: Mutex<Vec<Vec<u8>>>,
    flushes: Mutex<u32>,
}

impl PartIo for Memory {
    fn read(&self, index: usize, offset: u64, buffer: &mut [u8]) -> std::io::Result<()> {
        let parts = self.parts.lock().unwrap();
        buffer.copy_from_slice(&parts[index][offset as usize..offset as usize + buffer.len()]);
        Ok(())
    }

    fn write(&self, index: usize, offset: u64, buffer: &[u8]) -> std::io::Result<()> {
        let mut parts = self.parts.lock().unwrap();
        parts[index][offset as usize..offset as usize + buffer.len()].copy_from_slice(buffer);
        Ok(())
    }

    fn flush(&self) -> std::io::Result<()> {
        *self.flushes.lock().unwrap() += 1;
        Ok(())
    }
}

fn device() -> LayoutDevice<Memory> {
    let parts = vec![part(2048, 8, ESP_TYPE, 1, "a"), part(2064, 8, LINUX_ROOT_TYPE, 2, "b")];
    let memory =
        Memory { parts: Mutex::new(vec![vec![0xA1; 8 * 512], vec![0xB2; 8 * 512]]), flushes: Mutex::new(0) };
    LayoutDevice::new(Layout::new(512, DISK_GUID, parts).unwrap(), memory)
}

#[test]
fn the_disk_is_blank_and_takes_no_write_until_shown() {
    let disk = device();
    let mut buffer = vec![0xFF; 512 * 2];
    disk.read(0, &mut buffer).unwrap();
    assert!(buffer.iter().all(|&byte| byte == 0));
    disk.read(2048, &mut buffer).unwrap();
    assert!(buffer.iter().all(|&byte| byte == 0));
    assert!(matches!(disk.write(2048, &buffer), Err(DeviceError::Refused)));
    disk.show();
    disk.read(0, &mut buffer).unwrap();
    assert_eq!(&buffer[510..512], &[0x55, 0xAA]);
    assert_eq!(&buffer[512..520], b"EFI PART");
}

#[test]
fn reads_run_across_partitions_and_gaps() {
    let disk = device();
    disk.show();
    let mut buffer = vec![0xFF; 512 * 24];
    disk.read(2046, &mut buffer).unwrap();
    assert!(buffer[..1024].iter().all(|&byte| byte == 0));
    assert!(buffer[1024..1024 + 4096].iter().all(|&byte| byte == 0xA1));
    assert!(buffer[5120..5120 + 4096].iter().all(|&byte| byte == 0));
    assert!(buffer[9216..].iter().all(|&byte| byte == 0xB2));
}

#[test]
fn a_write_lands_in_its_partition_or_not_at_all() {
    let disk = device();
    disk.show();
    disk.write(2066, &[0x5A; 1024]).unwrap();
    let mut buffer = vec![0; 512 * 4];
    disk.read(2065, &mut buffer).unwrap();
    assert!(buffer[..512].iter().all(|&byte| byte == 0xB2));
    assert!(buffer[512..1536].iter().all(|&byte| byte == 0x5A));
    assert!(buffer[1536..].iter().all(|&byte| byte == 0xB2));

    // The last block of the first partition and the gap after it: nothing is written.
    assert!(matches!(disk.write(2055, &[0x77; 1024]), Err(DeviceError::Refused)));
    disk.read(2055, &mut buffer[..512]).unwrap();
    assert!(buffer[..512].iter().all(|&byte| byte == 0xA1));
    assert!(matches!(disk.write(0, &[0; 512]), Err(DeviceError::Refused)));
    assert!(matches!(disk.write(2048, &[0; 100]), Err(DeviceError::OutOfRange)));
    disk.flush().unwrap();
    assert_eq!(*disk_flushes(&disk), 1);
}

fn disk_flushes(disk: &LayoutDevice<Memory>) -> std::sync::MutexGuard<'_, u32> {
    disk_parts(disk).flushes.lock().unwrap()
}

fn disk_parts(disk: &LayoutDevice<Memory>) -> &Memory {
    disk.parts()
}

use super::*;
use std::io::Cursor;

#[test]
fn dump_module_names_are_sanitized_and_the_minidump_parser_reads_streams() {
    // Sanitized dump module names reject UNC/drive/traversal/ADS components and return bare filenames.
    assert_eq!(sanitize_dump_module_name(r"C:\bench\game.exe"), Some("game.exe"));
    assert_eq!(sanitize_dump_module_name(r"\\attacker\share\evil.dll"), Some("evil.dll"));
    assert_eq!(sanitize_dump_module_name(r"C:\dir\.."), None);
    assert_eq!(sanitize_dump_module_name(r"C:\dir\foo..bar.dll"), None);
    assert_eq!(sanitize_dump_module_name(r"C:\dir\evil.dll:stream"), None);
    assert_eq!(sanitize_dump_module_name(""), None);

    // Synthetic MDMP buffer with ExceptionStream + ModuleListStream + MemoryListStream.
    let mut dmp = vec![0u8; 512];
    dmp[0..4].copy_from_slice(&0x504D_444Du32.to_le_bytes()); // MDMP
    dmp[8..12].copy_from_slice(&3u32.to_le_bytes()); // 3 streams
    dmp[12..16].copy_from_slice(&32u32.to_le_bytes()); // dir RVA = 32
    // Dir 0: ExceptionStream (6), size 168, RVA 68
    dmp[32..36].copy_from_slice(&6u32.to_le_bytes());
    dmp[36..40].copy_from_slice(&168u32.to_le_bytes());
    dmp[40..44].copy_from_slice(&68u32.to_le_bytes());
    // Dir 1: ModuleListStream (4), size 112, RVA 240
    dmp[44..48].copy_from_slice(&4u32.to_le_bytes());
    dmp[48..52].copy_from_slice(&112u32.to_le_bytes());
    dmp[52..56].copy_from_slice(&240u32.to_le_bytes());
    // Dir 2: MemoryListStream (5), size 20, RVA 380
    dmp[56..60].copy_from_slice(&5u32.to_le_bytes());
    dmp[60..64].copy_from_slice(&20u32.to_le_bytes());
    dmp[64..68].copy_from_slice(&380u32.to_le_bytes());
    // ExceptionStream @ 68
    dmp[68..72].copy_from_slice(&77u32.to_le_bytes()); // tid
    dmp[76..80].copy_from_slice(&0xC000_0005u32.to_le_bytes()); // ACCESS_VIOLATION
    dmp[92..100].copy_from_slice(&0x7FF7_0000_1234u64.to_le_bytes()); // ExceptionAddress
    // ModuleListStream @ 240: 1 module, base 0x7FF7_0000_0000, size 0x10000, name RVA 420
    dmp[240..244].copy_from_slice(&1u32.to_le_bytes());
    dmp[244..252].copy_from_slice(&0x7FF7_0000_0000u64.to_le_bytes());
    dmp[252..256].copy_from_slice(&0x10000u32.to_le_bytes());
    dmp[264..268].copy_from_slice(&420u32.to_le_bytes());
    // MemoryListStream @ 380: 1 range VA 0x1000, size 8, RVA 480
    dmp[380..384].copy_from_slice(&1u32.to_le_bytes());
    dmp[384..392].copy_from_slice(&0x1000u64.to_le_bytes());
    dmp[392..396].copy_from_slice(&8u32.to_le_bytes());
    dmp[396..400].copy_from_slice(&480u32.to_le_bytes());
    // MINIDUMP_STRING @ 420: "C:\bench\game.exe"
    let mod_name: Vec<u16> = r"C:\bench\game.exe".encode_utf16().collect();
    dmp[420..424].copy_from_slice(&((mod_name.len() * 2) as u32).to_le_bytes());
    for (i, ch) in mod_name.iter().enumerate() {
        dmp[424 + i * 2..426 + i * 2].copy_from_slice(&ch.to_le_bytes());
    }
    // Memory bytes @ 480
    dmp[480..488].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());

    let mut cur = Cursor::new(dmp);
    let parsed = parse_minidump(&mut cur).unwrap();
    assert_eq!(parsed.exception_code, Some(0xC000_0005));
    assert_eq!(parsed.primary_proc_name().as_deref(), Some("game.exe"));
    assert_eq!(parsed.fallback_frames(), vec!["game.exe+0x1234"]);
    let mut mem = [0u8; 8];
    assert_eq!(read_virtual_memory(&mut cur, &parsed.mem_ranges, 0x1000, &mut mem), 8);
    assert_eq!(u64::from_le_bytes(mem), 0xDEAD_BEEF_CAFE_BABE);
}

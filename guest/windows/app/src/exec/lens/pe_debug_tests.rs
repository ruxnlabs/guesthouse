use super::*;
use std::io::Cursor;

fn build_synthetic_pe64_with_sections() -> Vec<u8> {
    let mut img = vec![0u8; 0x900];
    img[0..2].copy_from_slice(b"MZ");
    img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());

    let pe = 0x80usize;
    img[pe..pe + 4].copy_from_slice(b"PE\0\0");
    img[pe + 4..pe + 6].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    img[pe + 6..pe + 8].copy_from_slice(&3u16.to_le_bytes()); // 3 sections
    let opt_size: u16 = 240;
    img[pe + 20..pe + 22].copy_from_slice(&opt_size.to_le_bytes());

    let opt = pe + 24;
    img[opt..opt + 2].copy_from_slice(&PE32_PLUS_MAGIC.to_le_bytes());
    img[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
    img[opt + 108..opt + 112].copy_from_slice(&0u32.to_le_bytes()); // no data dirs

    // Section 0: .rdata (VA 0x2000, VirtualSize 0x100, RawSize 0x100, RawPtr 0x400)
    let s0 = opt + usize::from(opt_size);
    img[s0..s0 + 6].copy_from_slice(b".rdata");
    img[s0 + 8..s0 + 12].copy_from_slice(&0x100u32.to_le_bytes());
    img[s0 + 12..s0 + 16].copy_from_slice(&0x2000u32.to_le_bytes());
    img[s0 + 16..s0 + 20].copy_from_slice(&0x100u32.to_le_bytes());
    img[s0 + 20..s0 + 24].copy_from_slice(&0x400u32.to_le_bytes());
    img[0x400..0x408].copy_from_slice(&[0x01, 0x04, 0x02, 0x00, 0xDE, 0xAD, 0xBE, 0xEF]);

    // Section 1: .data with .bss tail (VA 0x3000, VirtualSize 0x300, RawSize 0x100, RawPtr 0x600)
    let s1 = s0 + 40;
    img[s1..s1 + 5].copy_from_slice(b".data");
    img[s1 + 8..s1 + 12].copy_from_slice(&0x300u32.to_le_bytes());
    img[s1 + 12..s1 + 16].copy_from_slice(&0x3000u32.to_le_bytes());
    img[s1 + 16..s1 + 20].copy_from_slice(&0x100u32.to_le_bytes());
    img[s1 + 20..s1 + 24].copy_from_slice(&0x600u32.to_le_bytes());
    img[0x6F0..0x700].fill(0x5A);

    // Section 2: pure .bss (VA 0x4000, VirtualSize 0x200, RawSize 0, RawPtr 0)
    let s2 = s1 + 40;
    img[s2..s2 + 4].copy_from_slice(b".bss");
    img[s2 + 8..s2 + 12].copy_from_slice(&0x200u32.to_le_bytes());
    img[s2 + 12..s2 + 16].copy_from_slice(&0x4000u32.to_le_bytes());
    img[s2 + 16..s2 + 20].copy_from_slice(&0u32.to_le_bytes());
    img[s2 + 20..s2 + 24].copy_from_slice(&0u32.to_le_bytes());
    img
}

#[test]
fn is_loaded_pdb_authorized_enforces_strict_search_dir_boundary_and_safety() {
    assert!(is_loaded_pdb_authorized(r"C:\pdbs\nuklear_hud_d3d11.pdb", r"C:\pdbs"));
    assert!(is_loaded_pdb_authorized(r"c:/PDBS/SubDir/App.PDB", r"D:\other;C:\pdbs\"));
    assert!(is_loaded_pdb_authorized(r"D:\sym\lua_cli.pdb", r";;C:\pdbs;D:\sym;;"));

    for (pdb, search) in [
        // Prefix-boundary bypass attempt: C:\pdbs2 must never match C:\pdbs.
        (r"C:\pdbs2\a.pdb", r"C:\pdbs"),
        (r"C:\pdbs_evil\a.pdb", r"C:\pdbs"),
        // Outside authorized directory (e.g. exe's own directory).
        (r"C:\bench\app.pdb", r"C:\pdbs"),
        (r"C:\Windows\System32\ntdll.pdb", r"C:\pdbs"),
        // Traversal, UNC, empty, wrong extension, bare .pdb, ADS, control chars.
        (r"C:\pdbs\..\evil\a.pdb", r"C:\pdbs"),
        (r"C:\pdbs\foo..bar.pdb", r"C:\pdbs"),
        (r"\\server\share\a.pdb", r"C:\pdbs"),
        ("", r"C:\pdbs"),
        (r"C:\pdbs\a.pdb", ""),
        (r"C:\pdbs\a.dll", r"C:\pdbs"),
        (r"C:\pdbs\.pdb", r"C:\pdbs"),
        (r"C:\pdbs\a.pdb:stream", r"C:\pdbs"),
        (r"C:\pdbs\sub:ads\a.pdb", r"C:\pdbs"),
        ("C:\\pdbs\\a.pdb\0", r"C:\pdbs"),
        ("C:\\pdbs\\a\n.pdb", r"C:\pdbs"),
        ("C:\\pdbs\\a\x7f.pdb", r"C:\pdbs"),
        (r"C:\pdbs\\a.pdb", r"C:\pdbs"),
        (r"C:\pdbs\a.pdb", r"\\"),
        (r"C:\pdbs\a.pdb", r"C:\pdbs\..\pdbs"),
    ] {
        assert!(
            !is_loaded_pdb_authorized(pdb, search),
            "must reject loaded_pdb={pdb:?} against search_path={search:?}"
        );
    }
}

#[test]
fn a_function_is_found_by_any_address_in_it_and_only_there() {
    let entry = |begin: u32, end: u32| [begin, end, 0x9000 + begin].map(u32::to_le_bytes).concat();
    let table = [entry(0x1000, 0x1010), entry(0x1010, 0x1080), entry(0x2000, 0x2004)].concat();
    let found = |rva| function_entry::<12>(&table, rva).map(|entry| le_u32(&entry[..4]));
    assert_eq!(found(0x1000), Some(0x1000));
    assert_eq!(found(0x100F), Some(0x1000));
    assert_eq!(found(0x1010), Some(0x1010));
    assert_eq!(found(0x2003), Some(0x2000));
    for outside in [0, 0xFFF, 0x1080, 0x1FFF, 0x2004, u32::MAX] {
        assert_eq!(found(outside), None, "{outside:#x}");
    }
    assert_eq!(function_entry::<12>(&[], 0x1000), None);
    assert_eq!(function_entry::<12>(&table[..11], 0x1000), None);

    let short = [0x1000u32, 1, 0x2000, 2].map(u32::to_le_bytes).concat();
    assert_eq!(function_entry::<8>(&short, 0x1FFF).map(|entry| le_u32(&entry[4..])), Some(1));
    assert_eq!(function_entry::<8>(&short, 0xFFF), None);

    // Dynamic dispatch by PE machine type selects 12-byte AMD64 vs 8-byte ARM64 entries.
    let (amd64_bytes, amd64_len) =
        function_entry_for_machine(IMAGE_FILE_MACHINE_AMD64, &table, 0x1015, |_| None).unwrap();
    assert_eq!(amd64_len, 12);
    assert_eq!(le_u32(&amd64_bytes[..4]), 0x1010);
    assert_eq!(le_u32(&amd64_bytes[4..8]), 0x1080);
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_AMD64, &table, 0x1080, |_| None), None);

    // ARM64 packed entry (flag=1, length = 4 words = 0x10 bytes at 0x1000..0x1010) and unpacked
    // .xdata entry (flag=0, xdata RVA = 0x5000, header length = 8 words = 0x20 bytes at 0x2000..0x2020).
    let packed_unwind: u32 = (4 << 2) | 1; // 4 * 4 = 0x10 bytes
    let xdata_rva: u32 = 0x5000;
    let arm64_table = [0x1000u32, packed_unwind, 0x2000, xdata_rva].map(u32::to_le_bytes).concat();
    let read_xdata = |rva: u32| (rva == xdata_rva).then_some(8u32 | (1 << 20)); // 8 * 4 = 0x20 bytes

    // Hit inside packed function [0x1000, 0x1010).
    let (arm64_bytes, arm64_len) =
        function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, 0x1000, read_xdata).unwrap();
    assert_eq!(arm64_len, 8);
    assert_eq!(le_u32(&arm64_bytes[..4]), 0x1000);
    assert_eq!(le_u32(&arm64_bytes[4..8]), packed_unwind);
    assert_eq!(&arm64_bytes[8..12], &[0; 4]);
    assert!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, 0x100F, read_xdata).is_some());

    // Gap after packed function (0x1010, 0x1020, 0x1FFF) must return None.
    for gap in [0x0FFF, 0x1010, 0x1020, 0x1FFF] {
        assert_eq!(
            function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, gap, read_xdata),
            None,
            "packed gap rva={gap:#x}"
        );
    }

    // Hit inside unpacked .xdata function [0x2000, 0x2020).
    let (unpacked_bytes, unpacked_len) =
        function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, 0x2000, read_xdata).unwrap();
    assert_eq!(unpacked_len, 8);
    assert_eq!(le_u32(&unpacked_bytes[..4]), 0x2000);
    assert_eq!(le_u32(&unpacked_bytes[4..8]), xdata_rva);
    assert!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, 0x201F, read_xdata).is_some());

    // Gap after unpacked function & past the last function (0x2020, 0x3000) must return None.
    for after in [0x2020, 0x2100, 0x3000, u32::MAX] {
        assert_eq!(
            function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, after, read_xdata),
            None,
            "unpacked gap/tail rva={after:#x}"
        );
    }

    // Unreadable .xdata RVA or zero unwind_data must return None.
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &arm64_table, 0x2004, |_| None), None);
    let zero_xdata = [0x1000u32, 0].map(u32::to_le_bytes).concat();
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &zero_xdata, 0x1000, |_| Some(16)), None);

    // Flag == 2 packed fragment uses the 11-bit packed length; flag == 3 links to a parent `.pdata`
    // entry rather than encoding a packed length and conservatively returns None.
    let fragment_unwind: u32 = (6 << 2) | 2; // 6 * 4 = 0x18 bytes
    let linked_flag3_unwind: u32 = (8 << 2) | 3;
    assert_eq!(arm64_function_length(fragment_unwind, |_| None), Some(0x18));
    assert_eq!(arm64_function_length(linked_flag3_unwind, |_| Some(16)), None);
    let flag_table = [0x1000u32, fragment_unwind, 0x2000, linked_flag3_unwind].map(u32::to_le_bytes).concat();
    assert!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &flag_table, 0x1017, |_| None).is_some());
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &flag_table, 0x1018, |_| None), None);
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &flag_table, 0x2000, |_| Some(16)), None);
    assert_eq!(function_entry_for_machine(IMAGE_FILE_MACHINE_ARM64, &flag_table, 0x2004, |_| Some(16)), None);

    assert_eq!(function_entry_for_machine(0x014C, &table, 0x1010, |_| None), None);
}

#[test]
fn the_function_table_is_read_from_where_the_image_has_it() {
    let mut img = build_synthetic_pe64_with_sections();
    assert!(read_function_table(&mut Cursor::new(&img)).is_empty());
    let opt = 0x80 + 24;
    img[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
    img[opt + 136..opt + 140].copy_from_slice(&0x2000u32.to_le_bytes());
    img[opt + 140..opt + 144].copy_from_slice(&12u32.to_le_bytes());
    let table = read_function_table(&mut Cursor::new(&img));
    assert_eq!(table, img[0x400..0x40C]);

    // Size exceeding the containing section (.rdata has VirtualSize/RawSize = 0x100) must be rejected
    // even though the backing file extends further (0x900 bytes).
    img[opt + 140..opt + 144].copy_from_slice(&0x104u32.to_le_bytes());
    assert!(read_function_table(&mut Cursor::new(&img)).is_empty());

    // Table starting near the end of .rdata and crossing the section boundary must be rejected.
    img[opt + 136..opt + 140].copy_from_slice(&0x20F8u32.to_le_bytes());
    img[opt + 140..opt + 144].copy_from_slice(&12u32.to_le_bytes());
    assert!(read_function_table(&mut Cursor::new(&img)).is_empty());

    // Overflowing size must be rejected.
    img[opt + 136..opt + 140].copy_from_slice(&0x2000u32.to_le_bytes());
    img[opt + 140..opt + 144].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(read_function_table(&mut Cursor::new(&img)).is_empty());
}

#[test]
fn pe_sections_and_virtual_memory_read_headers_sections_bss_and_bounds() {
    let img = build_synthetic_pe64_with_sections();
    let mut cur = Cursor::new(img);
    let info = parse_pe_image_info(&mut cur).expect("valid PE32+");
    assert_eq!(info.machine, IMAGE_FILE_MACHINE_AMD64);
    let (size_of_headers, sections) = (info.size_of_headers, info.sections);
    assert_eq!(size_of_headers, 0x200);
    assert_eq!(sections.len(), 3);

    // 1. Header read (within SizeOfHeaders, including clamped read near end of headers).
    let mut hdr = [0u8; 4];
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0, &mut hdr), 4);
    assert_eq!(&hdr[0..2], b"MZ");
    let mut hdr_tail = [0xFFu8; 32];
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0x1F0, &mut hdr_tail), 16);

    // 2. Section read (.rdata UNWIND_INFO bytes at VA 0x2000).
    let mut rdata = [0u8; 8];
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0x2000, &mut rdata), 8);
    assert_eq!(rdata, [0x01, 0x04, 0x02, 0x00, 0xDE, 0xAD, 0xBE, 0xEF]);

    // 3. Straddling raw -> .bss tail inside .data (16 initialized 0x5A bytes + 16 zero bytes).
    let mut straddle = [0xAAu8; 32];
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0x30F0, &mut straddle), 32);
    assert!(straddle[..16].iter().all(|&b| b == 0x5A));
    assert!(straddle[16..].iter().all(|&b| b == 0x00));

    // 4. Pure .bss zero-fill (and clamped to virtual_size).
    let mut bss = [0xCCu8; 32];
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0x41F0, &mut bss), 16);
    assert!(bss[..16].iter().all(|&b| b == 0x00));
    assert!(bss[16..].iter().all(|&b| b == 0xCC));

    // 5. Out-of-range RVAs (gap after headers, past section end, huge u64, empty dst).
    let mut probe = [0xEEu8; 16];
    for oob_rva in [0x200u64, 0x1FFF, 0x2100, 0x3300, 0x4200, u64::from(u32::MAX), u64::MAX] {
        assert_eq!(
            read_pe_virtual_memory(&mut cur, size_of_headers, &sections, oob_rva, &mut probe),
            0,
            "expected 0 for out-of-range RVA 0x{oob_rva:X}"
        );
    }
    assert_eq!(read_pe_virtual_memory(&mut cur, size_of_headers, &sections, 0x2000, &mut []), 0);
}

fn build_synthetic_pe_with_rsds(pe32_plus: bool, cv_path: &str) -> Vec<u8> {
    let mut img = vec![0u8; 0x800];
    // DOS header: "MZ" + e_lfanew = 0x80
    img[0..2].copy_from_slice(b"MZ");
    img[0x3C..0x40].copy_from_slice(&0x80u32.to_le_bytes());

    // NT signature + COFF header at 0x80
    let pe = 0x80usize;
    img[pe..pe + 4].copy_from_slice(b"PE\0\0");
    img[pe + 6..pe + 8].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections = 1
    let opt_size: u16 = if pe32_plus { 240 } else { 224 };
    img[pe + 20..pe + 22].copy_from_slice(&opt_size.to_le_bytes());

    // Optional Header at 0x98
    let opt = pe + 24;
    let magic: u16 = if pe32_plus { 0x020B } else { 0x010B };
    img[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
    img[opt + 60..opt + 64].copy_from_slice(&0x200u32.to_le_bytes()); // SizeOfHeaders
    let (num_rva_off, dd_off) = if pe32_plus { (108usize, 112usize) } else { (92usize, 96usize) };
    img[opt + num_rva_off..opt + num_rva_off + 4].copy_from_slice(&16u32.to_le_bytes());
    // Data Directory[6] (Debug): RVA 0x2000, size 56 (2 entries: type 16 + type 2 CODEVIEW)
    let dd6 = opt + dd_off + 6 * 8;
    img[dd6..dd6 + 4].copy_from_slice(&0x2000u32.to_le_bytes());
    img[dd6 + 4..dd6 + 8].copy_from_slice(&56u32.to_le_bytes());

    // Section header 0 (.rdata): VA 0x2000, VirtualSize 0x400, SizeOfRawData 0x400, PtrToRaw 0x400
    let sec = opt + usize::from(opt_size);
    img[sec..sec + 6].copy_from_slice(b".rdata");
    img[sec + 8..sec + 12].copy_from_slice(&0x400u32.to_le_bytes());
    img[sec + 12..sec + 16].copy_from_slice(&0x2000u32.to_le_bytes());
    img[sec + 16..sec + 20].copy_from_slice(&0x400u32.to_le_bytes());
    img[sec + 20..sec + 24].copy_from_slice(&0x400u32.to_le_bytes());

    // Debug Directory at file offset 0x400
    // Entry 0: type 16 (REPRO), skipped
    img[0x400 + 12..0x400 + 16].copy_from_slice(&16u32.to_le_bytes());
    // Entry 1: type 2 (CODEVIEW), SizeOfData = 24 + cv_path.len() + 1, PointerToRawData = 0x500
    let cv_len = (24 + cv_path.len() + 1) as u32;
    let e1 = 0x400 + 28;
    img[e1 + 12..e1 + 16].copy_from_slice(&2u32.to_le_bytes());
    img[e1 + 16..e1 + 20].copy_from_slice(&cv_len.to_le_bytes());
    img[e1 + 20..e1 + 24].copy_from_slice(&0x2100u32.to_le_bytes());
    img[e1 + 24..e1 + 28].copy_from_slice(&0x500u32.to_le_bytes());

    // RSDS payload at file offset 0x500
    img[0x500..0x504].copy_from_slice(b"RSDS");
    img[0x504..0x518].copy_from_slice(&[0x11u8; 20]); // GUID + Age
    let path_end = 0x518 + cv_path.len();
    img[0x518..path_end].copy_from_slice(cv_path.as_bytes());
    img[path_end] = 0;
    img
}

#[test]
fn pe_rsds_pdb_basename_parser_supports_pe32_pe32plus_and_sanitizes_untrusted_paths() {
    let named = |image: Vec<u8>| pdb_of_image(&mut Cursor::new(image)).unwrap().name;
    let pe64 = build_synthetic_pe_with_rsds(true, r"C:\build\out\nuklear_hud_d3d11.pdb");
    assert_eq!(
        pdb_of_image(&mut Cursor::new(pe64)),
        Some(PdbOfImage {
            guid: [0x11; 16],
            age: 0x1111_1111,
            name: Some("nuklear_hud_d3d11.pdb".to_owned())
        })
    );

    let pe32 = build_synthetic_pe_with_rsds(false, r"\\attacker\share\nuklear_hud_d3d11.PDB");
    assert_eq!(named(pe32).as_deref(), Some("nuklear_hud_d3d11.PDB"));

    let bad_ext = build_synthetic_pe_with_rsds(true, r"C:\build\evil.dll");
    assert_eq!(named(bad_ext), None);

    let bad_dotdot = build_synthetic_pe_with_rsds(true, r"C:\build\foo..bar.pdb");
    assert_eq!(named(bad_dotdot), None);

    assert_eq!(sanitize_pdb_basename("nuklear_hud_d3d11.pdb").as_deref(), Some("nuklear_hud_d3d11.pdb"));
    assert_eq!(sanitize_pdb_basename("/ci/out/app.pdb").as_deref(), Some("app.pdb"));
    for bad in
        ["", ".pdb", "..", r"C:\dir\..", r"C:\dir\", "foo..bar.pdb", "evil:ads.pdb", "app.exe", "bad\0.pdb"]
    {
        assert!(sanitize_pdb_basename(bad).is_none(), "must reject {bad:?}");
    }

    // Candidate PDB list prioritizes RSDS leaf over exe stem and deduplicates case-insensitively.
    assert_eq!(
        candidate_pdb_filenames(Some("nuklear_hud_d3d11.pdb"), r"C:\bench\nuklear_hud_sim.exe"),
        vec!["nuklear_hud_d3d11.pdb", "nuklear_hud_sim.pdb"]
    );
    assert_eq!(candidate_pdb_filenames(Some("lua_cli.PDB"), r"C:\bench\lua_cli.exe"), vec!["lua_cli.PDB"]);
}

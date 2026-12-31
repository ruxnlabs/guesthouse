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

    // Synthetic MDMP buffer with ExceptionStream + ModuleListStream + MemoryListStream + SystemInfoStream.
    let mut dmp = vec![0u8; 512];
    dmp[0..4].copy_from_slice(&0x504D_444Du32.to_le_bytes()); // MDMP
    dmp[8..12].copy_from_slice(&4u32.to_le_bytes()); // 4 streams
    dmp[12..16].copy_from_slice(&32u32.to_le_bytes()); // dir RVA = 32
    // Dir 0: ExceptionStream (6), size 168, RVA 80
    dmp[32..36].copy_from_slice(&6u32.to_le_bytes());
    dmp[36..40].copy_from_slice(&168u32.to_le_bytes());
    dmp[40..44].copy_from_slice(&80u32.to_le_bytes());
    // Dir 1: ModuleListStream (4), size 112, RVA 256
    dmp[44..48].copy_from_slice(&4u32.to_le_bytes());
    dmp[48..52].copy_from_slice(&112u32.to_le_bytes());
    dmp[52..56].copy_from_slice(&256u32.to_le_bytes());
    // Dir 2: MemoryListStream (5), size 20, RVA 380
    dmp[56..60].copy_from_slice(&5u32.to_le_bytes());
    dmp[60..64].copy_from_slice(&20u32.to_le_bytes());
    dmp[64..68].copy_from_slice(&380u32.to_le_bytes());
    // Dir 3: SystemInfoStream (7), size 56, RVA 404 (ProcessorArchitecture = 12 = ARM64)
    dmp[68..72].copy_from_slice(&7u32.to_le_bytes());
    dmp[72..76].copy_from_slice(&56u32.to_le_bytes());
    dmp[76..80].copy_from_slice(&404u32.to_le_bytes());
    // ExceptionStream @ 80
    dmp[80..84].copy_from_slice(&77u32.to_le_bytes()); // tid
    dmp[88..92].copy_from_slice(&0xC000_0005u32.to_le_bytes()); // ACCESS_VIOLATION
    dmp[104..112].copy_from_slice(&0x7FF7_0000_1234u64.to_le_bytes()); // ExceptionAddress
    // ModuleListStream @ 256: 1 module, base 0x7FF7_0000_0000, size 0x10000, name RVA 420
    dmp[256..260].copy_from_slice(&1u32.to_le_bytes());
    dmp[260..268].copy_from_slice(&0x7FF7_0000_0000u64.to_le_bytes());
    dmp[268..272].copy_from_slice(&0x10000u32.to_le_bytes());
    dmp[280..284].copy_from_slice(&420u32.to_le_bytes());
    // MemoryListStream @ 380: 1 range VA 0x1000, size 8, RVA 480
    dmp[380..384].copy_from_slice(&1u32.to_le_bytes());
    dmp[384..392].copy_from_slice(&0x1000u64.to_le_bytes());
    dmp[392..396].copy_from_slice(&8u32.to_le_bytes());
    dmp[396..400].copy_from_slice(&480u32.to_le_bytes());
    // SystemInfoStream @ 404: ProcessorArchitecture = 12 (ARM64)
    dmp[404..406].copy_from_slice(&12u16.to_le_bytes());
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
    assert_eq!(parsed.system_arch, Some(12));
    assert_eq!(parsed.primary_proc_name().as_deref(), Some("game.exe"));
    assert_eq!(parsed.fallback_frames(), vec!["game.exe+0x1234"]);
    let mut mem = [0u8; 8];
    assert_eq!(read_virtual_memory(&mut cur, &parsed.mem_ranges, 0x1000, &mut mem), 8);
    assert_eq!(u64::from_le_bytes(mem), 0xDEAD_BEEF_CAFE_BABE);
}

fn synthetic_amd64_context(flags: u32, rip: u64, rbp: u64, rsp: u64) -> Vec<u8> {
    let mut buf = vec![0u8; CONTEXT_AMD64_SIZE];
    buf[CONTEXT_AMD64_FLAGS_OFFSET..CONTEXT_AMD64_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
    buf[CONTEXT_AMD64_RSP_OFFSET..CONTEXT_AMD64_RSP_OFFSET + 8].copy_from_slice(&rsp.to_le_bytes());
    buf[CONTEXT_AMD64_RBP_OFFSET..CONTEXT_AMD64_RBP_OFFSET + 8].copy_from_slice(&rbp.to_le_bytes());
    buf[CONTEXT_AMD64_RIP_OFFSET..CONTEXT_AMD64_RIP_OFFSET + 8].copy_from_slice(&rip.to_le_bytes());
    buf
}

fn synthetic_arm64_context(flags: u32, pc: u64, fp: u64, sp: u64) -> Vec<u8> {
    let mut buf = vec![0u8; CONTEXT_ARM64_SIZE];
    buf[CONTEXT_ARM64_FLAGS_OFFSET..CONTEXT_ARM64_FLAGS_OFFSET + 4].copy_from_slice(&flags.to_le_bytes());
    buf[CONTEXT_ARM64_FP_OFFSET..CONTEXT_ARM64_FP_OFFSET + 8].copy_from_slice(&fp.to_le_bytes());
    buf[CONTEXT_ARM64_SP_OFFSET..CONTEXT_ARM64_SP_OFFSET + 8].copy_from_slice(&sp.to_le_bytes());
    buf[CONTEXT_ARM64_PC_OFFSET..CONTEXT_ARM64_PC_OFFSET + 8].copy_from_slice(&pc.to_le_bytes());
    buf
}

#[test]
fn dump_arch_and_registers_detect_amd64_and_arm64_contexts_dynamically() {
    let amd64 = synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_1234, 0x5000, 0x4F80);
    // Prism/x64 crash on ARM64 Windows: system info says ARM64 (12), context is AMD64.
    assert_eq!(
        detect_dump_arch(&amd64, 0x0001_4000_1234, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)),
        Some(DumpArch::Amd64)
    );
    assert_eq!(
        extract_initial_registers(DumpArch::Amd64, &amd64),
        Some(InitialFrame { pc: 0x0001_4000_1234, frame: 0x5000, stack: 0x4F80 })
    );

    // Extended AMD64 context (with XState tail) still detects AMD64.
    let mut amd64_ext = amd64.clone();
    amd64_ext.resize(CONTEXT_AMD64_SIZE + 512, 0);
    assert_eq!(detect_dump_arch(&amd64_ext, 0x0001_4000_1234, None, Some(12)), Some(DumpArch::Amd64));

    // Native ARM64 crash on ARM64 Windows.
    let arm64 = synthetic_arm64_context(CONTEXT_ARM64_FLAG | 0x1F, 0x7FF7_1000_2000, 0x8000, 0x7F00);
    assert_eq!(
        detect_dump_arch(&arm64, 0x7FF7_1000_2000, Some(IMAGE_FILE_MACHINE_ARM64), Some(12)),
        Some(DumpArch::Arm64)
    );
    assert_eq!(
        extract_initial_registers(DumpArch::Arm64, &arm64),
        Some(InitialFrame { pc: 0x7FF7_1000_2000, frame: 0x8000, stack: 0x7F00 })
    );
    assert_eq!(extract_initial_registers(DumpArch::Amd64, &arm64), None);

    // Ambiguous flags (e.g. AMD64 P1Home happens to contain CONTEXT_ARM64 bits) disambiguate
    // via exception_address first, then faulting module PE machine.
    let mut ambiguous = amd64.clone();
    ambiguous[0..4].copy_from_slice(&(CONTEXT_ARM64_FLAG | 0x07).to_le_bytes());
    assert_eq!(detect_dump_arch(&ambiguous, 0x0001_4000_1234, None, Some(12)), Some(DumpArch::Amd64));
    assert_eq!(
        detect_dump_arch(&ambiguous, 0, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)),
        Some(DumpArch::Amd64)
    );

    // Zeroed flags fall back cleanly via exact size / PE machine.
    let zero_amd64 = synthetic_amd64_context(0, 0, 0, 0);
    assert_eq!(detect_dump_arch(&zero_amd64, 0, None, None), Some(DumpArch::Amd64));
    let zero_arm64 = synthetic_arm64_context(0, 0, 0, 0);
    assert_eq!(detect_dump_arch(&zero_arm64, 0, None, None), Some(DumpArch::Arm64));

    // Too-short (e.g. 32-bit x86 716-byte) or unrecognizable oversized contexts return None.
    assert_eq!(detect_dump_arch(&[0u8; 716], 0x1000, Some(0x014C), Some(0)), None);
    assert_eq!(detect_dump_arch(&[0u8; 1500], 0, None, None), None);
}

#[test]
fn contradictory_padded_x86_and_truncated_amd64_contexts_return_none() {
    // Counterexample 1: 32-bit x86 context padded to 1232 bytes must NEVER become Amd64.
    let mut padded_x86 = vec![0u8; CONTEXT_AMD64_SIZE];
    padded_x86[0..4].copy_from_slice(&(CONTEXT_I386_FLAG | 0x1F).to_le_bytes());
    assert_eq!(detect_dump_arch(&padded_x86, 0x0040_1000, None, None), None);
    assert_eq!(detect_dump_arch(&padded_x86, 0x0040_1000, Some(0x014C), Some(9)), None);
    assert_eq!(detect_dump_arch(&padded_x86, 0, Some(0x014C), None), None);
    assert_eq!(detect_dump_arch(&vec![0u8; CONTEXT_AMD64_SIZE], 0, Some(0x014C), None), None);
    assert_eq!(detect_dump_arch(&vec![0u8; CONTEXT_AMD64_SIZE], 0, None, Some(0)), None);

    // Counterexample 2: AMD64 context truncated to 912 bytes must NEVER become Arm64.
    let full_amd64 = synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_1234, 0x5000, 0x4F80);
    let truncated_amd64 = &full_amd64[..CONTEXT_ARM64_SIZE];
    assert_eq!(detect_dump_arch(truncated_amd64, 0x0001_4000_1234, None, None), None);
    assert_eq!(detect_dump_arch(truncated_amd64, 0, None, Some(12)), None);
    assert_eq!(detect_dump_arch(truncated_amd64, 0, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)), None);

    // Even with zeroed ContextFlags, AMD64 PE / AMD64 SystemInfo / AMD64 RIP match on a 912 B
    // buffer must be recognized as truncated AMD64 rather than Arm64.
    let zero_912 = vec![0u8; CONTEXT_ARM64_SIZE];
    assert_eq!(detect_dump_arch(&zero_912, 0, Some(IMAGE_FILE_MACHINE_AMD64), None), None);
    assert_eq!(detect_dump_arch(&zero_912, 0, None, Some(9)), None);
    let mut rip_only_912 = vec![0u8; CONTEXT_ARM64_SIZE];
    rip_only_912[CONTEXT_AMD64_RIP_OFFSET..CONTEXT_AMD64_RIP_OFFSET + 8]
        .copy_from_slice(&0x0001_4000_1234u64.to_le_bytes());
    assert_eq!(detect_dump_arch(&rip_only_912, 0x0001_4000_1234, None, None), None);

    // Direct contradiction between ARM64 flags and AMD64 PE / SystemInfo returns None.
    let arm64 = synthetic_arm64_context(CONTEXT_ARM64_FLAG | 0x1F, 0x7FF7_1000_2000, 0x8000, 0x7F00);
    assert_eq!(detect_dump_arch(&arm64, 0x7FF7_1000_2000, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)), None);
    assert_eq!(detect_dump_arch(&arm64, 0x7FF7_1000_2000, None, Some(9)), None);
}

#[test]
fn all_three_contradictory_minidump_counterexamples_return_none_while_valid_dumps_pass() {
    // 1. 1232 B with CONTEXT_i386 at offset 0 AND CONTEXT_AMD64_FLAG at offset 0x30 -> None
    //    (unless corroborated by real AMD64 RIP or AMD64 PE machine).
    let mut x86_with_amd64_at_30 = vec![0u8; CONTEXT_AMD64_SIZE];
    x86_with_amd64_at_30[0..4].copy_from_slice(&(CONTEXT_I386_FLAG | 0x1F).to_le_bytes());
    x86_with_amd64_at_30[CONTEXT_AMD64_FLAGS_OFFSET..CONTEXT_AMD64_FLAGS_OFFSET + 4]
        .copy_from_slice(&(CONTEXT_AMD64_FLAG | 0x1F).to_le_bytes());
    assert_eq!(detect_dump_arch(&x86_with_amd64_at_30, 0x0040_1000, None, None), None);
    assert_eq!(detect_dump_arch(&x86_with_amd64_at_30, 0x0040_1000, None, Some(9)), None);
    assert_eq!(detect_dump_arch(&x86_with_amd64_at_30, 0x0040_1000, None, Some(12)), None);
    assert_eq!(detect_dump_arch(&x86_with_amd64_at_30, 0x0040_1000, Some(0x014C), Some(9)), None);
    assert_eq!(detect_dump_arch(&x86_with_amd64_at_30, 0, Some(IMAGE_FILE_MACHINE_ARM64), Some(12)), None);

    // Positive contrast: genuine 1232 B AMD64 dump whose P1Home at offset 0 happens to carry
    // 0x0001_0040 still resolves to Amd64 when RIP matches exception_address or PE is AMD64.
    let mut real_amd64_nonzero_p1home =
        synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_5678, 0x5000, 0x4F80);
    real_amd64_nonzero_p1home[0..4].copy_from_slice(&(CONTEXT_I386_FLAG | 0x40).to_le_bytes());
    assert_eq!(
        detect_dump_arch(&real_amd64_nonzero_p1home, 0x0001_4000_5678, None, Some(12)),
        Some(DumpArch::Amd64)
    );
    assert_eq!(
        detect_dump_arch(&real_amd64_nonzero_p1home, 0, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)),
        Some(DumpArch::Amd64)
    );

    // 2. 912 B with AMD64 flags at 0x30 AND ambiguous P1Home (ARM64 bits) at offset 0 under ARM64
    //    SystemInfo -> None whenever PC@0x108 does not prove ARM64.
    let mut trunc_amd64_ambiguous_p1home =
        synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_1234, 0x5000, 0x4F80);
    trunc_amd64_ambiguous_p1home[0..4].copy_from_slice(&(CONTEXT_ARM64_FLAG | 0x1F).to_le_bytes());
    trunc_amd64_ambiguous_p1home.truncate(CONTEXT_ARM64_SIZE);
    assert_eq!(detect_dump_arch(&trunc_amd64_ambiguous_p1home, 0, None, Some(12)), None);
    assert_eq!(
        detect_dump_arch(&trunc_amd64_ambiguous_p1home, 0, Some(IMAGE_FILE_MACHINE_ARM64), Some(12)),
        None
    );
    assert_eq!(detect_dump_arch(&trunc_amd64_ambiguous_p1home, 0x0001_4000_1234, None, Some(12)), None);
    assert_eq!(detect_dump_arch(&trunc_amd64_ambiguous_p1home, 0x7FF7_DEAD_BEEF, None, Some(12)), None);

    // Positive contrast: genuine 912 B ARM64 dump where register X5 at 0x30 happens to hold
    // CONTEXT_AMD64_FLAG still resolves to Arm64 when Pc@0x108 matches exception_address.
    let mut real_arm64_x5_collision =
        synthetic_arm64_context(CONTEXT_ARM64_FLAG | 0x1F, 0x7FF7_1000_2000, 0x8000, 0x7F00);
    real_arm64_x5_collision[CONTEXT_AMD64_FLAGS_OFFSET..CONTEXT_AMD64_FLAGS_OFFSET + 4]
        .copy_from_slice(&(CONTEXT_AMD64_FLAG | 0x1F).to_le_bytes());
    assert_eq!(
        detect_dump_arch(
            &real_arm64_x5_collision,
            0x7FF7_1000_2000,
            Some(IMAGE_FILE_MACHINE_ARM64),
            Some(12),
        ),
        Some(DumpArch::Arm64)
    );

    // 3. ARM64 PE with AMD64 SystemInfo (sys_arch == 9) and empty flags -> None (both 912 B & 1232 B).
    let zero_912 = vec![0u8; CONTEXT_ARM64_SIZE];
    let zero_1232 = vec![0u8; CONTEXT_AMD64_SIZE];
    assert_eq!(detect_dump_arch(&zero_912, 0, Some(IMAGE_FILE_MACHINE_ARM64), Some(9)), None);
    assert_eq!(detect_dump_arch(&zero_1232, 0, Some(IMAGE_FILE_MACHINE_ARM64), Some(9)), None);
    assert_eq!(
        detect_dump_arch(
            &synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_1234, 0x5000, 0x4F80),
            0x0001_4000_1234,
            Some(IMAGE_FILE_MACHINE_ARM64),
            Some(9),
        ),
        None
    );

    // Positive contrast: valid Prism x64 on ARM64 (AMD64 PE + ARM64 OS) and Prism x64 faulting in
    // an ARM64X system DLL (ARM64 PE + ARM64 OS + AMD64 context) still resolve to Amd64.
    let valid_amd64 = synthetic_amd64_context(CONTEXT_AMD64_FLAG | 0x1F, 0x0001_4000_1234, 0x5000, 0x4F80);
    assert_eq!(
        detect_dump_arch(&valid_amd64, 0x0001_4000_1234, Some(IMAGE_FILE_MACHINE_AMD64), Some(12)),
        Some(DumpArch::Amd64)
    );
    assert_eq!(
        detect_dump_arch(&valid_amd64, 0x0001_4000_1234, Some(IMAGE_FILE_MACHINE_ARM64), Some(12)),
        Some(DumpArch::Amd64)
    );
}

#[test]
fn module_list_limit_is_enforced_cumulatively_across_multiple_streams() {
    // Build a synthetic MDMP with two ModuleListStreams, each claiming 1500 valid modules (3000 total).
    // Cumulative limit MAX_MODULES (2048) must cap the parsed module list at 2048.
    let per_stream = 1500usize;
    let stream_bytes = 4 + per_stream * 108;
    let dir_rva = 32usize;
    let s0_rva = dir_rva + 2 * 12;
    let s1_rva = s0_rva + stream_bytes;
    let mut dmp = vec![0u8; s1_rva + stream_bytes];

    dmp[0..4].copy_from_slice(&0x504D_444Du32.to_le_bytes());
    dmp[8..12].copy_from_slice(&2u32.to_le_bytes());
    dmp[12..16].copy_from_slice(&(dir_rva as u32).to_le_bytes());

    for (idx, rva) in [s0_rva, s1_rva].into_iter().enumerate() {
        let d = dir_rva + idx * 12;
        dmp[d..d + 4].copy_from_slice(&STREAM_MODULE_LIST.to_le_bytes());
        dmp[d + 4..d + 8].copy_from_slice(&(stream_bytes as u32).to_le_bytes());
        dmp[d + 8..d + 12].copy_from_slice(&(rva as u32).to_le_bytes());

        dmp[rva..rva + 4].copy_from_slice(&(per_stream as u32).to_le_bytes());
        for m in 0..per_stream {
            let off = rva + 4 + m * 108;
            let base = 0x1000_0000u64 + ((idx * per_stream + m) as u64) * 0x10000;
            dmp[off..off + 8].copy_from_slice(&base.to_le_bytes());
            dmp[off + 8..off + 12].copy_from_slice(&0x1000u32.to_le_bytes());
        }
    }

    let parsed = parse_minidump(&mut Cursor::new(dmp)).unwrap();
    assert_eq!(parsed.modules.len(), MAX_MODULES);
}

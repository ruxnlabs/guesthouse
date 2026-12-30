use super::*;
use std::collections::BTreeMap;

#[derive(Debug, Default)]
struct MemoryTree {
    dirs: Vec<(String, u32)>,
    files: BTreeMap<String, (u32, Vec<u8>)>,
    current: Option<(String, u32, Vec<u8>)>,
}

impl PaxEntryHandler for MemoryTree {
    fn on_dir(&mut self, components: &[&str], mode: u32) -> Result<(), PaxError> {
        self.dirs.push((components.join("/"), mode));
        Ok(())
    }

    fn begin_file(&mut self, components: &[&str], size: u64, mode: u32) -> Result<(), PaxError> {
        let cap = usize::try_from(size.min(64 * 1024)).unwrap_or(0);
        self.current = Some((components.join("/"), mode, Vec::with_capacity(cap)));
        Ok(())
    }

    fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let Some((_, _, data)) = self.current.as_mut() else {
            return Err(PaxError::Malformed("chunk without active file".into()));
        };
        data.extend_from_slice(bytes);
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        let Some((path, mode, data)) = self.current.take() else {
            return Err(PaxError::Malformed("end_file without active file".into()));
        };
        self.files.insert(path, (mode, data));
        Ok(())
    }
}

fn unpack_chunked(
    archive: &[u8],
    limits: PaxLimits,
    chunk_size: usize,
) -> Result<(MemoryTree, PaxStats), PaxError> {
    let mut unpacker = PaxUnpacker::new(MemoryTree::default(), limits);
    for chunk in archive.chunks(chunk_size) {
        unpacker.feed(chunk)?;
    }
    unpacker.finish()
}

fn raw_tar_with_header(block: [u8; TAR_BLOCK_SIZE], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&block);
    out.extend_from_slice(body);
    out.resize(out.len() + padding_for(body.len() as u64), 0);
    out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    out
}

#[test]
fn round_trip_files_empty_dirs_utf8_and_long_names_across_chunk_sizes() {
    let long_name = "a".repeat(180);
    let deep_long =
        format!("{}/{}/{}.bin", "dir_segment_".repeat(8), "nested_part_".repeat(8), "leaf_".repeat(20));
    assert!(deep_long.len() > 260);
    let binary_payload: Vec<u8> = (0..1500).map(|i| (i % 251) as u8).collect();

    let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
    writer.write_dir("empty_dir", 0o755).unwrap();
    writer.write_dir("nested", 0o750).unwrap();
    writer.write_dir("nested/empty_child", 0o700).unwrap();
    writer.begin_file("zero.txt", 0, 0o644).unwrap();
    writer.end_file().unwrap();
    writer.begin_file("nested/Übung.txt", 5, 0o640).unwrap();
    writer.write_file_chunk(b"hello").unwrap();
    writer.end_file().unwrap();
    writer.begin_file(&long_name, 7, 0o755).unwrap();
    writer.write_file_chunk(b"1234567").unwrap();
    writer.end_file().unwrap();
    writer.begin_file(&deep_long, binary_payload.len() as u64, 0o600).unwrap();
    for piece in binary_payload.chunks(137) {
        writer.write_file_chunk(piece).unwrap();
    }
    writer.end_file().unwrap();
    let (archive, write_stats) = writer.finish().unwrap();

    assert_eq!(write_stats, PaxStats { files: 4, dirs: 3, bytes: 5 + 7 + binary_payload.len() as u64 });

    for chunk_size in [1, 7, 511, 512, 513, 4096, archive.len()] {
        let (tree, read_stats) = unpack_chunked(&archive, PaxLimits::default(), chunk_size).unwrap();
        assert_eq!(read_stats, write_stats, "chunk_size={chunk_size}");
        assert_eq!(
            tree.dirs,
            vec![("empty_dir".into(), 0o755), ("nested".into(), 0o750), ("nested/empty_child".into(), 0o700),]
        );
        assert_eq!(tree.files.get("zero.txt"), Some(&(0o644, vec![])));
        assert_eq!(tree.files.get("nested/Übung.txt"), Some(&(0o640, b"hello".to_vec())));
        assert_eq!(tree.files.get(&long_name), Some(&(0o755, b"1234567".to_vec())));
        assert_eq!(tree.files.get(&deep_long), Some(&(0o600, binary_payload.clone())));
    }
}

#[test]
fn empty_directory_archive_round_trips_with_zero_entries() {
    let writer = PaxWriter::new(Vec::new(), PaxLimits::default());
    let (archive, stats) = writer.finish().unwrap();
    assert_eq!(archive.len(), TAR_BLOCK_SIZE * 2);
    assert_eq!(stats, PaxStats { files: 0, dirs: 0, bytes: 0 });
    let (tree, read_stats) = unpack_chunked(&archive, PaxLimits::default(), 13).unwrap();
    assert_eq!(read_stats, stats);
    assert!(tree.dirs.is_empty() && tree.files.is_empty());
}

#[test]
fn pax_record_length_boundaries_are_exact() {
    for val_len in [1usize, 2, 3, 4, 89, 90, 91, 92, 990, 991, 992, 993] {
        let val = "x".repeat(val_len);
        let mut buf = Vec::new();
        push_pax_record(&mut buf, "path", &val);
        let parsed = parse_pax_records(&buf).unwrap();
        assert_eq!(parsed.path.as_deref(), Some(val.as_str()), "val_len={val_len}");
    }
}

#[test]
fn rejects_unsafe_paths_including_windows_reserved_and_separators() {
    let bad_paths = [
        "",
        "/",
        "/etc/passwd",
        r"\Windows\System32",
        "..",
        "../escape",
        "a/../b",
        "a/./b",
        ".",
        "a//b",
        r"a\b",
        "C:/Windows",
        "file.txt:stream",
        "file.txt::$DATA",
        "a/CON",
        "a/nul.txt",
        "COM1.log",
        "LPT³.bin",
        "trailing.",
        "trailing ",
        "bad<name",
        "bad>name",
        "bad\"name",
        "bad|name",
        "bad?name",
        "bad*name",
        "a\nb",
        "a\0b",
    ];
    for raw in bad_paths {
        assert!(
            matches!(validate_archive_rel_path(raw, false, true), Err(PaxError::UnsafePath(_))),
            "expected UnsafePath for {raw:?}"
        );
    }
    assert!(matches!(validate_archive_rel_path("dir/", false, true), Err(PaxError::UnsafePath(_))));
    assert_eq!(validate_archive_rel_path("dir/", true, true), Ok(vec!["dir"]));

    // Crafted archive with absolute path or .. inside PAX header is rejected.
    for evil in ["/abs/file", "../escape", "sub/../escape", "CON.txt", r"a\b"] {
        let mut pax = Vec::new();
        push_pax_record(&mut pax, "path", evil);
        let mut archive = Vec::new();
        archive.extend_from_slice(
            &build_ustar_header(b"PaxHeaders.0/e", 0o644, pax.len() as u64, b'x').unwrap(),
        );
        archive.extend_from_slice(&pax);
        archive.resize(archive.len() + padding_for(pax.len() as u64), 0);
        archive.extend_from_slice(&build_ustar_header(b"placeholder", 0o644, 0, b'0').unwrap());
        archive.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        let err = unpack_chunked(&archive, PaxLimits::default(), 64).err().unwrap();
        assert!(matches!(err, PaxError::UnsafePath(_)), "{evil:?} -> {err:?}");
    }
}

#[test]
fn rejects_symlinks_hardlinks_special_files_and_global_pax() {
    for typeflag in *b"123467gLKZ" {
        let hdr = build_ustar_header(b"entry", 0o644, 0, typeflag).unwrap();
        let archive = raw_tar_with_header(hdr, &[]);
        let err = unpack_chunked(&archive, PaxLimits::default(), 512).err().unwrap();
        assert_eq!(err, PaxError::UnsupportedEntryType(typeflag), "typeflag={typeflag:#x}");
    }

    // Non-empty linkname on a type '0' entry is rejected.
    let mut hdr = build_ustar_header(b"entry", 0o644, 0, b'0').unwrap();
    hdr[157..160].copy_from_slice(b"abc");
    // Recompute checksum so header passes checksum and hits linkname check.
    hdr[148..156].fill(b' ');
    let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
    hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    let archive = raw_tar_with_header(hdr, &[]);
    assert!(matches!(unpack_chunked(&archive, PaxLimits::default(), 512), Err(PaxError::Malformed(_))));

    // PAX linkpath record is rejected.
    let mut pax = Vec::new();
    push_pax_record(&mut pax, "linkpath", "/etc/passwd");
    let mut archive = Vec::new();
    archive.extend_from_slice(&build_ustar_header(b"PaxHeaders.0/e", 0o644, pax.len() as u64, b'x').unwrap());
    archive.extend_from_slice(&pax);
    archive.resize(archive.len() + padding_for(pax.len() as u64), 0);
    archive.extend_from_slice(&build_ustar_header(b"entry", 0o644, 0, b'0').unwrap());
    archive.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    assert_eq!(
        unpack_chunked(&archive, PaxLimits::default(), 512).err(),
        Some(PaxError::UnsupportedEntryType(b'2'))
    );
}

#[test]
fn enforces_entry_byte_and_hidden_limits_while_streaming() {
    // Byte limit on writer & unpacker.
    let mut writer = PaxWriter::new(Vec::new(), PaxLimits { max_bytes: 10, ..PaxLimits::default() });
    writer.begin_file("a", 6, 0o644).unwrap();
    writer.write_file_chunk(b"123456").unwrap();
    writer.end_file().unwrap();
    assert_eq!(writer.begin_file("b", 5, 0o644), Err(PaxError::SizeLimitExceeded { max_bytes: 10 }));

    let mut full = PaxWriter::new(Vec::new(), PaxLimits::default());
    full.begin_file("a", 6, 0o644).unwrap();
    full.write_file_chunk(b"123456").unwrap();
    full.end_file().unwrap();
    full.begin_file("b", 5, 0o644).unwrap();
    full.write_file_chunk(b"12345").unwrap();
    full.end_file().unwrap();
    let (archive, _) = full.finish().unwrap();

    // Unpacker fails immediately on header of "b" before writing its bytes.
    let err =
        unpack_chunked(&archive, PaxLimits { max_bytes: 10, ..PaxLimits::default() }, 128).err().unwrap();
    assert_eq!(err, PaxError::SizeLimitExceeded { max_bytes: 10 });

    // Entry limit counts files + dirs.
    let err =
        unpack_chunked(&archive, PaxLimits { max_entries: 1, ..PaxLimits::default() }, 128).err().unwrap();
    assert_eq!(err, PaxError::EntryLimitExceeded { max_entries: 1 });

    // Hidden path refusal when allow_hidden == false.
    let mut hidden_w = PaxWriter::new(Vec::new(), PaxLimits::default());
    hidden_w.begin_file("sub/.env", 3, 0o644).unwrap();
    hidden_w.write_file_chunk(b"sec").unwrap();
    hidden_w.end_file().unwrap();
    let (hidden_archive, _) = hidden_w.finish().unwrap();
    assert!(matches!(
        unpack_chunked(&hidden_archive, PaxLimits { allow_hidden: false, ..PaxLimits::default() }, 64),
        Err(PaxError::HiddenPath(_))
    ));
}

#[test]
fn rejects_duplicate_conflicting_and_case_colliding_paths() {
    let build_raw = |entries: &[(&str, bool)]| {
        let mut out = Vec::new();
        for &(path, is_dir) in entries {
            out.extend_from_slice(
                &encode_entry_headers(path, is_dir, 0, if is_dir { 0o755 } else { 0o644 }, true).unwrap(),
            );
        }
        out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        out
    };

    for bad in [
        vec![("a.txt", false), ("a.txt", false)],
        vec![("dir", true), ("dir", true)],
        vec![("a", false), ("a/b.txt", false)],
        vec![("a/b.txt", false), ("a", false)],
    ] {
        // 1. PaxWriter refuses duplicate/conflicting entries up front before writing them.
        let mut w = PaxWriter::new(Vec::new(), PaxLimits::default());
        let mut wrote_err = None;
        for &(path, is_dir) in &bad {
            let res = if is_dir {
                w.write_dir(path, 0o755)
            } else {
                w.begin_file(path, 0, 0o644).and_then(|()| w.end_file())
            };
            if let Err(err) = res {
                wrote_err = Some(err);
                break;
            }
        }
        assert!(matches!(wrote_err, Some(PaxError::DuplicatePath(_))), "writer {bad:?} -> {wrote_err:?}");

        // 2. PaxUnpacker also rejects crafted archives with the same conflicts.
        let archive = build_raw(&bad);
        assert!(
            matches!(unpack_chunked(&archive, PaxLimits::default(), 512), Err(PaxError::DuplicatePath(_))),
            "unpacker {bad:?}"
        );
    }

    // Case-distinct names pass on case-sensitive Linux, fail with case_insensitive=true (Windows)
    // on both PaxWriter and PaxUnpacker.
    let mut w_ci = PaxWriter::new(Vec::new(), PaxLimits::default().with_case_insensitive(true));
    w_ci.begin_file("Readme.txt", 0, 0o644).unwrap();
    w_ci.end_file().unwrap();
    assert!(matches!(w_ci.begin_file("readme.txt", 0, 0o644), Err(PaxError::DuplicatePath(_))));

    let mixed = build_raw(&[("Readme.txt", false), ("readme.txt", false)]);
    assert!(unpack_chunked(&mixed, PaxLimits::default(), 512).is_ok());
    assert!(matches!(
        unpack_chunked(&mixed, PaxLimits::default().with_case_insensitive(true), 512),
        Err(PaxError::DuplicatePath(_))
    ));
}

#[test]
fn rejects_truncation_bad_checksum_trailing_data_and_dangling_pax() {
    let mut w = PaxWriter::new(Vec::new(), PaxLimits::default());
    w.begin_file("a.txt", 4, 0o644).unwrap();
    w.write_file_chunk(b"test").unwrap();
    w.end_file().unwrap();
    let (archive, _) = w.finish().unwrap();

    // Truncated before second zero block.
    assert_eq!(
        unpack_chunked(&archive[..archive.len() - TAR_BLOCK_SIZE], PaxLimits::default(), 512).err(),
        Some(PaxError::Truncated)
    );
    assert_eq!(
        unpack_chunked(&archive[..archive.len() - 1], PaxLimits::default(), 512).err(),
        Some(PaxError::Truncated)
    );

    // Corrupted checksum.
    let mut bad_sum = archive.clone();
    bad_sum[0] ^= 1;
    assert!(matches!(unpack_chunked(&bad_sum, PaxLimits::default(), 512), Err(PaxError::Malformed(_))));

    // Non-zero trailing garbage after EOF marker.
    let mut trailing = archive.clone();
    trailing.extend_from_slice(&[1u8; TAR_BLOCK_SIZE]);
    assert!(matches!(unpack_chunked(&trailing, PaxLimits::default(), 512), Err(PaxError::Malformed(_))));

    // Dangling PAX header before EOF blocks.
    let mut pax = Vec::new();
    push_pax_record(&mut pax, "path", "orphan.txt");
    let mut dangling = Vec::new();
    dangling
        .extend_from_slice(&build_ustar_header(b"PaxHeaders.0/e", 0o644, pax.len() as u64, b'x').unwrap());
    dangling.extend_from_slice(&pax);
    dangling.resize(dangling.len() + padding_for(pax.len() as u64), 0);
    dangling.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    assert!(matches!(unpack_chunked(&dangling, PaxLimits::default(), 512), Err(PaxError::Malformed(_))));
}

#[test]
fn rejects_excessive_depth_and_component_lengths() {
    let deep = vec!["d"; MAX_DIR_DEPTH + 1].join("/");
    assert!(matches!(validate_archive_rel_path(&deep, false, true), Err(PaxError::UnsafePath(_))));
    let long_component = "x".repeat(MAX_COMPONENT_BYTES + 1);
    assert!(matches!(validate_archive_rel_path(&long_component, false, true), Err(PaxError::UnsafePath(_))));
}

#[test]
fn wire_v1_broker_session_refuses_recursive_copy_open() {
    use crate::frame::{Frame, FrameType};
    use crate::messages::{CpOpen, CpPutOpen, Hello, OpenKind, encode_open};
    use crate::result::ExecError;
    use crate::session::{BrokerEvent, BrokerSession};

    let mut session = BrokerSession::new(4);
    let hello = Hello::new(1, 4);
    session
        .receive(Frame { kind: FrameType::Hello, stream_id: 0, payload: hello.encode().to_vec() })
        .unwrap();
    for (sid, open) in [
        (1, OpenKind::CpGet(CpOpen { path: "/tmp/dir".into(), recursive: true })),
        (
            2,
            OpenKind::CpPut(CpPutOpen {
                path: "/tmp/dir".into(),
                size_hint: None,
                mode: None,
                recursive: true,
            }),
        ),
    ] {
        let frame = Frame { kind: FrameType::Open, stream_id: sid, payload: encode_open(&open).unwrap() };
        match session.receive(frame).unwrap() {
            BrokerEvent::Refused { stream_id, result } => {
                assert_eq!(stream_id, sid);
                assert_eq!(result.error(), Some(ExecError::StartFailed));
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }
}

#[test]
fn implicit_parent_directories_count_toward_entry_limit_without_double_counting() {
    // 3 files in distinct implicit parents = 6 unique filesystem entries -> exceeds max_entries = 5.
    let mut raw = Vec::new();
    for i in 0..3 {
        raw.extend_from_slice(&encode_entry_headers(&format!("d{i}/f.txt"), false, 0, 0o644, true).unwrap());
    }
    raw.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    let limits = PaxLimits { max_entries: 5, ..PaxLimits::default() };
    assert!(matches!(
        unpack_chunked(&raw, limits, 512),
        Err(PaxError::EntryLimitExceeded { max_entries: 5 })
    ));

    // 5,001 files with distinct implicit parents = 10,002 unique entries -> exceeds MCP 10,000 cap.
    let mut many = Vec::new();
    for i in 0..5_001 {
        many.extend_from_slice(&encode_entry_headers(&format!("p{i:04}/f"), false, 0, 0o644, true).unwrap());
    }
    many.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    let mcp_limits = PaxLimits::for_mcp(1024 * 1024, false);
    assert!(matches!(
        unpack_chunked(&many, mcp_limits, 4096),
        Err(PaxError::EntryLimitExceeded { max_entries: MCP_CP_DIR_MAX_ENTRIES })
    ));

    // Implicit parent followed by explicit dir header transitions without double-counting.
    let mut transition = Vec::new();
    transition.extend_from_slice(&encode_entry_headers("sub/a.txt", false, 0, 0o644, true).unwrap());
    transition.extend_from_slice(&encode_entry_headers("sub", true, 0, 0o755, true).unwrap());
    transition.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    let exact_two = PaxLimits { max_entries: 2, ..PaxLimits::default() };
    let (tree, stats) = unpack_chunked(&transition, exact_two, 512).unwrap();
    assert_eq!((stats.files, stats.dirs), (1, 1));
    assert_eq!(tree.dirs, vec![("sub".to_owned(), 0o755)]);
    assert_eq!(tree.files.len(), 1);
}

#[test]
fn writer_counts_implicit_parent_directories_against_entry_limit_without_double_counting() {
    let lim = PaxLimits { max_entries: 2, ..PaxLimits::default() };
    let mut w = PaxWriter::new(Vec::new(), lim);
    let err = w.begin_file("a/b/file.txt", 1, 0o644).unwrap_err();
    assert_eq!(err, PaxError::EntryLimitExceeded { max_entries: 2 });
    let msg = err.to_string();
    assert!(msg.contains("2 entries"), "{msg}");
    assert!(msg.contains("smaller subfolders"), "{msg}");

    // Implicit parent followed by explicit dir header fits within exact cap of 2 without double-counting.
    let mut ok = PaxWriter::new(Vec::new(), lim);
    ok.begin_file("sub/a.txt", 0, 0o644).unwrap();
    ok.end_file().unwrap();
    ok.write_dir("sub", 0o755).unwrap();
    let (tar, stats) = ok.finish().unwrap();
    assert_eq!((stats.files, stats.dirs), (1, 1));
    let (_, unpacked) = unpack_chunked(&tar, lim, 512).unwrap();
    assert_eq!((unpacked.files, unpacked.dirs), (1, 1));
}

#[test]
fn writer_and_unpacker_reject_cumulative_pax_header_limit_with_helpful_message() {
    // 3,764-byte prefix -> ~3,781-byte PAX record per entry -> crosses 16 MiB before 4,500 entries.
    let base_prefix = vec!["k".repeat(250); 15].join("/");
    let mut w = PaxWriter::new(std::io::sink(), PaxLimits::default());
    let mut hit = None;
    for i in 0..4_500u32 {
        let p = format!("{base_prefix}/f{i:04}");
        if let Err(err) = w.write_dir(&p, 0o755) {
            hit = Some((i, err));
            break;
        }
    }
    let (at, err) = hit.expect("writer must fail once cumulative PAX headers exceed 16 MiB");
    assert!(at > 4_000 && at < 4_500, "unexpected failure index {at}");
    assert_eq!(err, PaxError::PaxHeaderLimitExceeded { max_bytes: MAX_TOTAL_PAX_BYTES });
    let msg = err.to_string();
    assert!(msg.contains("16 MiB") && msg.contains("PAX header metadata limit"), "{msg}");
    assert!(msg.contains("smaller subfolders") && msg.contains("shorten long paths"), "{msg}");

    // Crafted raw archive exceeding 16 MiB PAX headers produces the exact same error in PaxUnpacker.
    let mut unpacker = PaxUnpacker::new(MemoryTree::default(), PaxLimits::default());
    let mut unpack_err = None;
    for i in 0..4_500u32 {
        let p = format!("{base_prefix}/u{i:04}");
        let hdr = encode_entry_headers(&p, true, 0, 0o755, true).unwrap();
        if let Err(err) = unpacker.feed(&hdr) {
            unpack_err = Some(err);
            break;
        }
    }
    assert_eq!(unpack_err, Some(PaxError::PaxHeaderLimitExceeded { max_bytes: MAX_TOTAL_PAX_BYTES }));
}

#[test]
fn writer_and_unpacker_reject_seen_path_table_limit_with_helpful_message() {
    // 170 distinct roots at depth 120 (~600 KiB PAX << 16 MiB, ~20,400 entries << 100k) exceed 32 MiB seen paths.
    let tail: String = (0..119).map(|j| format!("{j:030}")).collect::<Vec<_>>().join("/");
    let mut w = PaxWriter::new(std::io::sink(), PaxLimits::default());
    let mut hit = None;
    for i in 0..170u32 {
        let p = format!("r{i:04}/{tail}");
        if let Err(err) = w.begin_file(&p, 0, 0o644).and_then(|()| w.end_file()) {
            hit = Some((i, err));
            break;
        }
    }
    let (at, err) = hit.expect("writer must fail once tracked path metadata exceeds 32 MiB");
    assert!(at > 100 && at < 170, "unexpected failure index {at}");
    assert_eq!(err, PaxError::PathTableLimitExceeded { max_bytes: MAX_SEEN_PATH_BYTES });
    let msg = err.to_string();
    assert!(msg.contains("32 MiB") && msg.contains("tracked path metadata limit"), "{msg}");
    assert!(msg.contains("smaller subfolders") && msg.contains("flatten deep directory trees"), "{msg}");

    // Crafted raw archive exceeding 32 MiB seen paths produces the exact same error in PaxUnpacker.
    let mut unpacker = PaxUnpacker::new(MemoryTree::default(), PaxLimits::default());
    let mut unpack_err = None;
    for i in 0..170u32 {
        let p = format!("u{i:04}/{tail}");
        let hdr = encode_entry_headers(&p, false, 0, 0o644, true).unwrap();
        if let Err(err) = unpacker.feed(&hdr) {
            unpack_err = Some(err);
            break;
        }
    }
    assert_eq!(unpack_err, Some(PaxError::PathTableLimitExceeded { max_bytes: MAX_SEEN_PATH_BYTES }));
}

fn recompute_checksum(block: &mut [u8; TAR_BLOCK_SIZE]) {
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

fn make_raw_pax_entry(pax_body: &[u8], linkname_on_x: bool) -> Vec<u8> {
    let mut xhdr = build_ustar_header(b"PaxHeaders.0/entry", 0o644, pax_body.len() as u64, b'x').unwrap();
    if linkname_on_x {
        xhdr[157..161].copy_from_slice(b"evil");
        recompute_checksum(&mut xhdr);
    }
    let fhdr = build_ustar_header(b"f.txt", 0o644, 1, b'0').unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(&xhdr);
    out.extend_from_slice(pax_body);
    out.resize(out.len() + padding_for(pax_body.len() as u64), 0);
    out.extend_from_slice(&fhdr);
    out.push(b'X');
    out.resize(out.len() + padding_for(1), 0);
    out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    out
}

#[test]
fn unpacker_rejects_nonzero_bytes_after_nul_in_ustar_name_and_prefix() {
    for (label, offset) in [("name", 50usize), ("prefix", 360usize)] {
        let mut hdr = build_ustar_header(b"ok.txt", 0o644, 0, b'0').unwrap();
        if label == "prefix" {
            hdr[345..348].copy_from_slice(b"sub");
        }
        hdr[offset] = b'Z';
        recompute_checksum(&mut hdr);
        let mut archive = Vec::from(hdr);
        archive.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
        let err = unpack_chunked(&archive, PaxLimits::default(), 512).unwrap_err();
        assert!(matches!(err, PaxError::Malformed(_)), "{label}: {err:?}");
        assert!(err.to_string().contains(label), "{label}: {err}");
    }
}

#[test]
fn unpacker_rejects_nonempty_linkname_on_pax_extended_header() {
    let mut pax = Vec::new();
    push_pax_record(&mut pax, "path", "f.txt");
    let archive = make_raw_pax_entry(&pax, true);
    let err = unpack_chunked(&archive, PaxLimits::default(), 512).unwrap_err();
    assert!(matches!(err, PaxError::Malformed(_)), "{err:?}");
    assert!(err.to_string().contains("linkname"), "{err}");
}

#[test]
fn unpacker_rejects_nul_byte_in_unknown_pax_keyword_value() {
    let raw_rec = b"14 vendor=a\x00b\n";
    let archive = make_raw_pax_entry(raw_rec, false);
    let err = unpack_chunked(&archive, PaxLimits::default(), 512).unwrap_err();
    assert!(matches!(err, PaxError::Malformed(_)), "{err:?}");
    assert!(err.to_string().contains("NUL"), "{err}");

    // Unknown keyword without NUL stays accepted.
    let mut benign = Vec::new();
    push_pax_record(&mut benign, "vendor", "ok");
    let ok_archive = make_raw_pax_entry(&benign, false);
    let (tree, stats) = unpack_chunked(&ok_archive, PaxLimits::default(), 512).unwrap();
    assert_eq!((stats.files, tree.files.len()), (1, 1));
}

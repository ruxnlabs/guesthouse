// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Tests for negotiated NBD `TRIM` and `WRITE_ZEROES` commands and zero semantics.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RecordedOp {
    kind: u16,
    flags: u16,
    offset: u64,
    length: u32,
}

#[derive(Default)]
struct OpsServerConfig {
    export: MockExport,
    trim_enotsup: bool,
    write_zeroes_enotsup: bool,
    no_hole_enotsup: bool,
    fail_kind_once: Option<(u16, u32)>,
}

type OpLog = Arc<Mutex<Vec<RecordedOp>>>;

fn start_ops_server(cfg: OpsServerConfig, initial: Vec<u8>) -> (UnixStream, OpLog, JoinHandle<Vec<u8>>) {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let log_srv = Arc::clone(&log);
    let handle = thread::spawn(move || {
        let mut disk = initial;
        let mut fail_once = cfg.fail_kind_once;
        if !mock_handshake(&mut theirs, &cfg.export) {
            return disk;
        }
        loop {
            let mut req = [0u8; 28];
            if !mock_read_exact(&mut theirs, &mut req) {
                break;
            }
            let flags = u16::from_be_bytes(req[4..6].try_into().unwrap());
            let kind = u16::from_be_bytes(req[6..8].try_into().unwrap());
            let cookie = u64::from_be_bytes(req[8..16].try_into().unwrap());
            let offset = u64::from_be_bytes(req[16..24].try_into().unwrap());
            let length = u32::from_be_bytes(req[24..28].try_into().unwrap());
            if kind == CMD_DISC {
                break;
            }
            log_srv.lock().unwrap().push(RecordedOp { kind, flags, offset, length });

            let mut payload = Vec::new();
            if kind == CMD_WRITE {
                payload.resize(length as usize, 0);
                if !mock_read_exact(&mut theirs, &mut payload) {
                    break;
                }
            }

            let mut reply = Vec::new();
            reply.extend(SIMPLE_REPLY_MAGIC.to_be_bytes());
            if let Some((fk, code)) = fail_once
                && fk == kind
            {
                fail_once = None;
                reply.extend(code.to_be_bytes());
                reply.extend(cookie.to_be_bytes());
            } else {
                match kind {
                    CMD_READ => {
                        reply.extend(0u32.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                        let at = offset as usize;
                        reply.extend(&disk[at..at + length as usize]);
                    }
                    CMD_WRITE => {
                        let at = offset as usize;
                        disk[at..at + payload.len()].copy_from_slice(&payload);
                        reply.extend(0u32.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    }
                    CMD_TRIM => {
                        let code = if cfg.export.flags & FLAG_SEND_TRIM == 0 {
                            EINVAL
                        } else if cfg.trim_enotsup {
                            NBD_ENOTSUP as u32
                        } else {
                            // Deliberately leave non-zero sentinel bytes on TRIM to prove
                            // `write_zeroes` never confuses TRIM with guaranteed zeroing.
                            let at = offset as usize;
                            disk[at..at + length as usize].fill(0xde);
                            0
                        };
                        reply.extend(code.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    }
                    CMD_WRITE_ZEROES => {
                        let code = if cfg.export.flags & FLAG_SEND_WRITE_ZEROES == 0 {
                            EINVAL
                        } else if cfg.write_zeroes_enotsup
                            || (cfg.no_hole_enotsup && flags & CMD_FLAG_NO_HOLE != 0)
                        {
                            NBD_ENOTSUP as u32
                        } else {
                            let at = offset as usize;
                            disk[at..at + length as usize].fill(0);
                            0
                        };
                        reply.extend(code.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    }
                    CMD_FLUSH => {
                        reply.extend(0u32.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    }
                    _ => {
                        reply.extend(EINVAL.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    }
                }
            }
            if theirs.write_all(&reply).is_err() {
                break;
            }
        }
        disk
    });
    (ours, log, handle)
}

#[test]
fn trim_and_write_zeroes_are_only_sent_when_offered_by_the_server() {
    // 1. Neither TRIM nor WRITE_ZEROES offered: discard is a no-op, write_zeroes uses CMD_WRITE.
    let export =
        MockExport { size: 16 * 1024, flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH, ..Default::default() };
    let (ours, log, srv) =
        start_ops_server(OpsServerConfig { export, ..Default::default() }, vec![0x77; 16 * 1024]);
    let img = NbdBackend::connect_image(ours, "plain".into(), false).unwrap();
    img.discard(0, 4096).unwrap();
    img.write_zeroes(4096, 2048, true).unwrap();
    img.write_zeroes(8192, 1024, false).unwrap();
    let ops = log.lock().unwrap().clone();
    assert!(ops.iter().all(|op| op.kind == CMD_WRITE), "{ops:?}");
    let mut back = vec![0xff; 16 * 1024];
    // SAFETY: `back` is writable for 16 KiB.
    unsafe { img.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
    assert!(back[..4096].iter().all(|&b| b == 0x77));
    assert!(back[4096..6144].iter().all(|&b| b == 0));
    assert!(back[8192..9216].iter().all(|&b| b == 0));
    drop(img);
    let _ = srv.join();

    // 2. TRIM offered WITHOUT WRITE_ZEROES: discard sends TRIM, write_zeroes(unmap=true) still
    //    writes real zeroes via CMD_WRITE and NEVER substitutes TRIM.
    let trim_only = MockExport {
        size: 16 * 1024,
        flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_TRIM,
        ..Default::default()
    };
    let (ours, log, srv) =
        start_ops_server(OpsServerConfig { export: trim_only, ..Default::default() }, vec![0x55; 16 * 1024]);
    let img = NbdBackend::connect_image(ours, "trim-only".into(), false).unwrap();
    img.discard(512, 1024).unwrap();
    img.write_zeroes(4096, 2048, true).unwrap();
    let ops = log.lock().unwrap().clone();
    assert_eq!(
        ops,
        [
            RecordedOp { kind: CMD_TRIM, flags: 0, offset: 512, length: 1024 },
            RecordedOp { kind: CMD_WRITE, flags: 0, offset: 4096, length: 2048 },
        ]
    );
    let mut back = vec![0xff; 2048];
    // SAFETY: `back` is writable for 2048 bytes.
    unsafe { img.readv(4096, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
    assert!(back.iter().all(|&b| b == 0), "write_zeroes must guarantee zero bytes");
    drop(img);
    let _ = srv.join();
}

#[test]
fn negotiated_trim_and_write_zeroes_respect_alignment_no_hole_and_max_block() {
    let export = MockExport {
        size: 32 * 1024,
        flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_TRIM | FLAG_SEND_WRITE_ZEROES,
        max_block: 4096,
        ..Default::default()
    };
    let (ours, log, srv) =
        start_ops_server(OpsServerConfig { export, ..Default::default() }, vec![0x88; 32 * 1024]);
    let img = NbdBackend::connect_image(ours, "caps".into(), false).unwrap();

    // Unaligned discard edges stay untouched: [100..2600) trims only [512..2560).
    img.discard(100, 2500).unwrap();
    // Sub-block discard sends nothing.
    img.discard(100, 300).unwrap();
    // WRITE_ZEROES with unmap=true -> flags=0, split at 4096.
    img.write_zeroes(4096, 6144, true).unwrap();
    // WRITE_ZEROES with unmap=false -> flags=CMD_FLAG_NO_HOLE, split at 4096.
    img.write_zeroes(16_384, 5120, false).unwrap();

    let ops = log.lock().unwrap().clone();
    assert_eq!(
        ops,
        [
            RecordedOp { kind: CMD_TRIM, flags: 0, offset: 512, length: 2048 },
            RecordedOp { kind: CMD_WRITE_ZEROES, flags: 0, offset: 4096, length: 4096 },
            RecordedOp { kind: CMD_WRITE_ZEROES, flags: 0, offset: 8192, length: 2048 },
            RecordedOp { kind: CMD_WRITE_ZEROES, flags: CMD_FLAG_NO_HOLE, offset: 16_384, length: 4096 },
            RecordedOp { kind: CMD_WRITE_ZEROES, flags: CMD_FLAG_NO_HOLE, offset: 20_480, length: 1024 },
        ]
    );
    let mut back = vec![0x11; 32 * 1024];
    // SAFETY: `back` is writable for 32 KiB.
    unsafe { img.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
    assert!(back[..512].iter().all(|&b| b == 0x88));
    assert!(back[2560..4096].iter().all(|&b| b == 0x88));
    assert!(back[4096..10_240].iter().all(|&b| b == 0));
    assert!(back[16_384..21_504].iter().all(|&b| b == 0));
    drop(img);
    let _ = srv.join();
}

#[test]
fn enotsup_on_trim_or_write_zeroes_falls_back_cleanly_and_io_errors_do_not_poison_flush() {
    let flags = FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_TRIM | FLAG_SEND_WRITE_ZEROES;
    let export = MockExport { size: 16 * 1024, flags, ..Default::default() };

    // 1. TRIM ENOTSUP disables further trims without marking flush lost; NO_HOLE ENOTSUP falls back
    //    to explicit zero writes while keeping unmap=true using CMD_WRITE_ZEROES.
    let (ours, log, srv) = start_ops_server(
        OpsServerConfig {
            export: export.clone(),
            trim_enotsup: true,
            no_hole_enotsup: true,
            ..Default::default()
        },
        vec![0xaa; 16 * 1024],
    );
    let img = NbdBackend::connect_image(ours, "fallback".into(), false).unwrap();
    img.discard(0, 4096).unwrap();
    img.discard(4096, 4096).unwrap();
    img.write_zeroes(0, 1024, false).unwrap();
    img.write_zeroes(4096, 1024, true).unwrap();
    img.flush().unwrap();

    let ops = log.lock().unwrap().clone();
    assert_eq!(ops.iter().filter(|op| op.kind == CMD_TRIM).count(), 1, "asked trim only once");
    assert!(ops.iter().any(|op| op.kind == CMD_WRITE && op.offset == 0 && op.length == 1024));
    assert!(ops.iter().any(|op| op.kind == CMD_WRITE_ZEROES && op.flags == 0 && op.offset == 4096));
    drop(img);
    let disk = srv.join().unwrap();
    assert!(disk[..1024].iter().all(|&b| b == 0));
    assert!(disk[4096..5120].iter().all(|&b| b == 0));

    // 2. Real EIO on TRIM or WRITE_ZEROES is returned to the guest without poisoning later flushes.
    for fail_kind in [CMD_TRIM, CMD_WRITE_ZEROES] {
        let (ours, _log, srv) = start_ops_server(
            OpsServerConfig {
                export: export.clone(),
                fail_kind_once: Some((fail_kind, EIO)),
                ..Default::default()
            },
            vec![0xbb; 16 * 1024],
        );
        let img = NbdBackend::connect_image(ours, "err".into(), false).unwrap();
        let err = if fail_kind == CMD_TRIM {
            img.discard(0, 4096).unwrap_err()
        } else {
            img.write_zeroes(0, 4096, true).unwrap_err()
        };
        assert_eq!(err.raw_os_error(), Some(EIO as i32));
        img.flush().unwrap();
        drop(img);
        let _ = srv.join();
    }
}

#[test]
fn partition_write_zeroes_sends_up_to_one_mib_chunks_on_the_wire() {
    let export = MockExport {
        size: 4 << 20,
        flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_FUA,
        min_block: 512,
        preferred: 4096,
        max_block: 8 << 20,
    };
    let (ours, log, srv) =
        start_ops_server(OpsServerConfig { export, ..Default::default() }, vec![0xaa; 4 << 20]);
    let part = NbdBackend::connect(ours, "part-zero".into()).unwrap();

    part.write_zeroes(0, 512 << 10, true).unwrap();
    part.write_zeroes(1 << 20, 2 << 20, true).unwrap();
    let ops = log.lock().unwrap().clone();
    assert_eq!(
        ops,
        [
            RecordedOp { kind: CMD_WRITE, flags: 0, offset: 0, length: 512 << 10 },
            RecordedOp { kind: CMD_WRITE, flags: 0, offset: 1 << 20, length: 1 << 20 },
            RecordedOp { kind: CMD_WRITE, flags: 0, offset: 2 << 20, length: 1 << 20 },
        ]
    );
    drop(part);
    let disk = srv.join().unwrap();
    assert!(disk[..(512 << 10)].iter().all(|&b| b == 0));
    assert!(disk[(512 << 10)..(1 << 20)].iter().all(|&b| b == 0xaa));
    assert!(disk[(1 << 20)..(3 << 20)].iter().all(|&b| b == 0));
}

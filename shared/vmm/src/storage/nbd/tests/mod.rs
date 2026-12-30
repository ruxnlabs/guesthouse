// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1

mod deadlines;
mod full_flush;
mod ops;
mod pipeline;
mod throwaway;

use super::*;
use crate::storage::last_saves::{EXIT_NOT_SAVED, LastSaves, Save};
use crate::storage::patience::last_flush;
use guesthouse_nbd_server::{BlockDevice, BlockError, Ended, serve};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::process::Command;
use std::sync::{Arc, Condvar};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const BLOCKS: u64 = 1024;

/// A disk whose first eight blocks can't be written, as a made disk's table can't.
struct Disk {
    block: u32,
    bytes: Mutex<Vec<u8>>,
    flushes: Mutex<u32>,
}

impl BlockDevice for Disk {
    fn block_size(&self) -> u32 {
        self.block
    }

    fn blocks(&self) -> u64 {
        BLOCKS
    }

    fn read(&self, lba: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        let at = (lba * u64::from(self.block)) as usize;
        buffer.copy_from_slice(&self.bytes.lock().unwrap()[at..at + buffer.len()]);
        Ok(())
    }

    fn write(&self, lba: u64, buffer: &[u8]) -> Result<(), BlockError> {
        if lba < 8 {
            return Err(BlockError::Refused);
        }
        let at = (lba * u64::from(self.block)) as usize;
        self.bytes.lock().unwrap()[at..at + buffer.len()].copy_from_slice(buffer);
        Ok(())
    }

    fn flush(&self) -> Result<(), BlockError> {
        *self.flushes.lock().unwrap() += 1;
        Ok(())
    }
}

fn served(block: u32) -> (Arc<Disk>, NbdBackend, JoinHandle<Ended>) {
    let bytes = Mutex::new(vec![7; (BLOCKS * u64::from(block)) as usize]);
    let disk = Arc::new(Disk { block, bytes, flushes: Mutex::new(0) });
    let (ours, theirs) = UnixStream::pair().unwrap();
    let serving = disk.clone();
    let server = thread::spawn(move || serve(theirs.try_clone().unwrap(), theirs, serving.as_ref()).unwrap());
    (disk, NbdBackend::connect(ours, "gh1".into()).unwrap(), server)
}

#[derive(Clone)]
struct MockExport {
    size: u64,
    flags: u16,
    min_block: u32,
    preferred: u32,
    max_block: u32,
}

impl Default for MockExport {
    fn default() -> Self {
        Self {
            size: 64 * 1024,
            flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_FUA,
            min_block: 1,
            preferred: 4096,
            max_block: 33_554_432,
        }
    }
}

fn mock_read_exact(stream: &mut UnixStream, buf: &mut [u8]) -> bool {
    stream.read_exact(buf).is_ok()
}

fn mock_handshake(stream: &mut UnixStream, export: &MockExport) -> bool {
    let mut greeting = Vec::new();
    greeting.extend(NBDMAGIC.to_be_bytes());
    greeting.extend(IHAVEOPT.to_be_bytes());
    greeting.extend((FLAG_FIXED_NEWSTYLE | FLAG_NO_ZEROES).to_be_bytes());
    if stream.write_all(&greeting).is_err() {
        return false;
    }
    let mut header = [0u8; 4 + 8 + 4 + 4];
    if !mock_read_exact(stream, &mut header) {
        return false;
    }
    let opt = u32::from_be_bytes(header[12..16].try_into().unwrap());
    let len = u32::from_be_bytes(header[16..20].try_into().unwrap()) as usize;
    let mut data = vec![0u8; len];
    if !mock_read_exact(stream, &mut data) {
        return false;
    }

    let send_reply = |stream: &mut UnixStream, reply_type: u32, payload: &[u8]| -> bool {
        let mut msg = Vec::new();
        msg.extend(OPTION_REPLY_MAGIC.to_be_bytes());
        msg.extend(opt.to_be_bytes());
        msg.extend(reply_type.to_be_bytes());
        msg.extend((payload.len() as u32).to_be_bytes());
        msg.extend(payload);
        stream.write_all(&msg).is_ok()
    };

    let mut info_export = Vec::new();
    info_export.extend(INFO_EXPORT.to_be_bytes());
    info_export.extend(export.size.to_be_bytes());
    info_export.extend(export.flags.to_be_bytes());
    if !send_reply(stream, REP_INFO, &info_export) {
        return false;
    }
    let mut info_sizes = Vec::new();
    info_sizes.extend(INFO_BLOCK_SIZE.to_be_bytes());
    info_sizes.extend(export.min_block.to_be_bytes());
    info_sizes.extend(export.preferred.to_be_bytes());
    info_sizes.extend(export.max_block.to_be_bytes());
    if !send_reply(stream, REP_INFO, &info_sizes) {
        return false;
    }
    send_reply(stream, REP_ACK, &[])
}

struct MockServerStats {
    max_seen_length: Mutex<u32>,
    requests: Mutex<Vec<(u16, u64, u32)>>,
}

fn start_mock_image_server(
    export: MockExport,
    initial: Vec<u8>,
) -> (UnixStream, Arc<MockServerStats>, JoinHandle<Vec<u8>>) {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let stats =
        Arc::new(MockServerStats { max_seen_length: Mutex::new(0), requests: Mutex::new(Vec::new()) });
    let stats_thread = Arc::clone(&stats);
    let handle = thread::spawn(move || {
        let mut disk = initial;
        if !mock_handshake(&mut theirs, &export) {
            return disk;
        }
        loop {
            let mut req = [0u8; 28];
            if !mock_read_exact(&mut theirs, &mut req) {
                break;
            }
            assert_eq!(u32::from_be_bytes(req[0..4].try_into().unwrap()), REQUEST_MAGIC);
            let kind = u16::from_be_bytes(req[6..8].try_into().unwrap());
            let cookie = u64::from_be_bytes(req[8..16].try_into().unwrap());
            let offset = u64::from_be_bytes(req[16..24].try_into().unwrap());
            let length = u32::from_be_bytes(req[24..28].try_into().unwrap());
            if kind == CMD_DISC {
                break;
            }
            {
                let mut max_seen = stats_thread.max_seen_length.lock().unwrap();
                *max_seen = (*max_seen).max(length);
            }
            stats_thread.requests.lock().unwrap().push((kind, offset, length));

            let mut reply = Vec::new();
            reply.extend(SIMPLE_REPLY_MAGIC.to_be_bytes());
            let too_big = length > export.max_block;
            match kind {
                CMD_READ => {
                    if too_big {
                        reply.extend(EINVAL.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                    } else {
                        reply.extend(0u32.to_be_bytes());
                        reply.extend(cookie.to_be_bytes());
                        let at = offset as usize;
                        reply.extend(&disk[at..at + length as usize]);
                    }
                }
                CMD_WRITE => {
                    let mut payload = vec![0u8; length as usize];
                    if !mock_read_exact(&mut theirs, &mut payload) {
                        break;
                    }
                    let code = if too_big {
                        EINVAL
                    } else {
                        let at = offset as usize;
                        disk[at..at + length as usize].copy_from_slice(&payload);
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
            if theirs.write_all(&reply).is_err() {
                break;
            }
        }
        disk
    });
    (ours, stats, handle)
}

#[test]
fn the_real_server_s_disk_is_read_written_and_flushed_in_its_own_blocks() {
    for block in [512u32, 4096] {
        let (disk, drive, server) = served(block);
        assert_eq!(drive.capacity_bytes(), BLOCKS * u64::from(block));
        assert_eq!((drive.logical_block_size(), drive.physical_block_size()), (block, 4096));
        assert!(drive.writeback() && !drive.read_only());

        let bytes: Vec<u8> = (0..4 * block as usize).map(|at| (at / 3) as u8).collect();
        let (one, other) = bytes.split_at(100);
        let offset = 16 * u64::from(block);
        // SAFETY: the spans are pieces of `bytes`.
        unsafe { drive.writev(offset, &[(one.as_ptr(), 100), (other.as_ptr(), other.len())]) }.unwrap();
        drive.write_zeroes(offset + u64::from(block), u64::from(block), true).unwrap();
        drive.discard(offset, u64::from(block)).unwrap();
        drive.flush().unwrap();
        assert_eq!(*disk.flushes.lock().unwrap(), 1);

        let mut back = vec![9u8; bytes.len()];
        // SAFETY: the span is all of `back`.
        unsafe { drive.readv(offset, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
        let mut wanted = bytes.clone();
        wanted[block as usize..2 * block as usize].fill(0);
        assert!(back == wanted, "{block}-byte blocks");
        drop(drive);
        assert_eq!(server.join().unwrap(), Ended::Done);
    }
}

#[test]
fn a_refused_write_fails_alone_and_a_server_that_goes_fails_everything_after() {
    let (_disk, drive, server) = served(512);
    let sector = [1u8; 512];
    // SAFETY: the span is live and readable.
    let refused = unsafe { drive.writev(0, &[(sector.as_ptr(), 512)]) }.unwrap_err();
    assert_eq!(refused.raw_os_error(), Some(libc::EPERM));
    // SAFETY: as above.
    unsafe { drive.writev(8 * 512, &[(sector.as_ptr(), 512)]) }.unwrap();
    // SAFETY: as above, and refused before anything is sent.
    assert!(unsafe { drive.writev(100, &[(sector.as_ptr(), 512)]) }.is_err());

    drive.session.shutdown_socket_for_test();
    assert!(drive.flush().is_err());
    assert!(drive.session.is_dead_for_test());
    assert_eq!(drive.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    drop(server);
}

#[test]
fn a_stream_that_is_no_nbd_server_is_refused() {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    theirs.write_all(&[0x41; 64]).unwrap();
    assert!(NbdBackend::connect(ours, "gh1".into()).is_err());
}

#[test]
fn image_mode_maps_one_byte_minimum_to_512_and_partitions_mode_still_refuses_it() {
    let export = MockExport::default();
    let (ours_part, _stats, srv_part) = start_mock_image_server(export.clone(), vec![0; 64 * 1024]);
    assert!(NbdBackend::connect(ours_part, "part".into()).is_err());
    let _ = srv_part.join();

    let (ours_img, _stats, srv_img) = start_mock_image_server(export, vec![0x33; 64 * 1024]);
    let img = NbdBackend::connect_image(ours_img, "win0".into(), false).unwrap();
    assert_eq!(img.capacity_bytes(), 64 * 1024);
    assert_eq!(img.logical_block_size(), 512);
    assert_eq!(img.physical_block_size(), 4096);
    assert!(img.writeback() && !img.read_only());

    let mut unaligned = [0u8; 256];
    // SAFETY: refused before any memory is touched.
    assert!(unsafe { img.readv(0, &mut [(unaligned.as_mut_ptr(), 256)]) }.is_err());
    drop(img);
    let _ = srv_img.join();
}

#[test]
fn image_handshake_checks_block_size_capacity_writability_flush_and_max_request() {
    let cases = [
        ("zero min block", MockExport { min_block: 0, ..Default::default() }, false),
        ("sub-sector min block", MockExport { min_block: 64, ..Default::default() }, false),
        ("non-power-of-two min block", MockExport { min_block: 1000, ..Default::default() }, false),
        ("oversized min block", MockExport { min_block: 8192, ..Default::default() }, false),
        ("zero capacity", MockExport { size: 0, ..Default::default() }, false),
        ("partial-block capacity", MockExport { size: 1000, ..Default::default() }, false),
        ("missing HAS_FLAGS", MockExport { flags: FLAG_SEND_FLUSH, ..Default::default() }, false),
        ("missing SEND_FLUSH on writable", MockExport { flags: FLAG_HAS_FLAGS, ..Default::default() }, false),
        (
            "read-only server when writable expected",
            MockExport { flags: FLAG_HAS_FLAGS | FLAG_READ_ONLY | FLAG_SEND_FLUSH, ..Default::default() },
            false,
        ),
        (
            "writable server when read-only expected",
            MockExport { flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH, ..Default::default() },
            true,
        ),
        ("zero max block", MockExport { max_block: 0, ..Default::default() }, false),
        ("max block smaller than guest block", MockExport { max_block: 256, ..Default::default() }, false),
    ];
    for (label, export, read_only) in cases {
        let (ours, _stats, server) = start_mock_image_server(export, vec![0; 4096]);
        let res = NbdBackend::connect_image(ours, "img".into(), read_only);
        assert!(res.is_err(), "expected failure for {label}");
        let _ = server.join();
    }

    // A read-only image export without SEND_FLUSH is accepted, allows reads, and refuses writes.
    let ro_export = MockExport { flags: FLAG_HAS_FLAGS | FLAG_READ_ONLY, ..Default::default() };
    let (ours, stats, server) = start_mock_image_server(ro_export, vec![0x5c; 64 * 1024]);
    let img = NbdBackend::connect_image(ours, "ro".into(), true).unwrap();
    assert!(img.read_only());
    let mut back = [0u8; 1024];
    // SAFETY: `back` is writable for its length.
    unsafe { img.readv(512, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap();
    assert_eq!(back, [0x5c; 1024]);
    // SAFETY: `back` is readable.
    assert_eq!(
        unsafe { img.writev(512, &[(back.as_ptr(), 512)]) }.unwrap_err().kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(img.discard(0, 512).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(img.write_zeroes(0, 512, false).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    img.flush().unwrap();
    assert_eq!(stats.requests.lock().unwrap().len(), 1, "only the read reached the server");
    drop(img);
    let _ = server.join();
}

#[test]
fn requests_larger_than_server_maximum_are_split_into_aligned_chunks() {
    // Unaligned maximum (2300 bytes) must be rounded down to a multiple of 512 (2048 bytes).
    let export = MockExport { size: 32 * 1024, max_block: 2300, ..Default::default() };
    let (ours, stats, server) = start_mock_image_server(export, vec![0x11; 32 * 1024]);
    let img = NbdBackend::connect_image(ours, "split".into(), false).unwrap();

    let payload: Vec<u8> = (0..7 * 1024).map(|i| ((i * 13 + 5) & 0xff) as u8).collect();
    let (p1, rest) = payload.split_at(700);
    let (p2, p3) = rest.split_at(3100);
    // SAFETY: slices cover `payload`.
    unsafe { img.writev(1024, &[(p1.as_ptr(), p1.len()), (p2.as_ptr(), p2.len()), (p3.as_ptr(), p3.len())]) }
        .unwrap();
    img.write_zeroes(2048, 3072, true).unwrap();

    let mut back = vec![0u8; payload.len()];
    let (b1, b2) = back.split_at_mut(1900);
    // SAFETY: slices cover `back`.
    unsafe { img.readv(1024, &mut [(b1.as_mut_ptr(), b1.len()), (b2.as_mut_ptr(), b2.len())]) }.unwrap();

    let mut expected = payload.clone();
    expected[1024..4096].fill(0);
    assert_eq!(back, expected);

    assert!(
        *stats.max_seen_length.lock().unwrap() <= 2048,
        "max seen length was {}",
        *stats.max_seen_length.lock().unwrap()
    );
    let write_chunks: Vec<u32> = stats
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|(k, _, _)| *k == CMD_WRITE)
        .map(|(_, _, l)| *l)
        .collect();
    // 7 KiB write -> [2048, 2048, 2048, 1024]; 3 KiB write_zeroes -> [2048, 1024].
    assert_eq!(write_chunks, [2048, 2048, 2048, 1024, 2048, 1024]);
    drop(img);
    let _ = server.join();
}

#[derive(Clone, Copy)]
enum FaultAction {
    /// Reply with NBD error `code` for the next request of `kind` while keeping the stream open.
    ErrorOnce { kind: u16, code: u32 },
    /// Read the next `CMD_WRITE` completely, apply it to disk, then close the socket without replying.
    DropAfterWrite,
}

fn start_fault_server(
    export: MockExport,
    initial: Vec<u8>,
    faults: Vec<FaultAction>,
) -> (UnixStream, Arc<MockServerStats>, JoinHandle<Vec<u8>>) {
    let (ours, mut theirs) = UnixStream::pair().unwrap();
    let stats =
        Arc::new(MockServerStats { max_seen_length: Mutex::new(0), requests: Mutex::new(Vec::new()) });
    let stats_thread = Arc::clone(&stats);
    let handle = thread::spawn(move || {
        let mut disk = initial;
        let mut faults = VecDeque::from(faults);
        if !mock_handshake(&mut theirs, &export) {
            return disk;
        }
        loop {
            let mut req = [0u8; 28];
            if !mock_read_exact(&mut theirs, &mut req) {
                break;
            }
            let kind = u16::from_be_bytes(req[6..8].try_into().unwrap());
            let cookie = u64::from_be_bytes(req[8..16].try_into().unwrap());
            let offset = u64::from_be_bytes(req[16..24].try_into().unwrap());
            let length = u32::from_be_bytes(req[24..28].try_into().unwrap());
            if kind == CMD_DISC {
                break;
            }
            stats_thread.requests.lock().unwrap().push((kind, offset, length));

            let mut payload = Vec::new();
            if kind == CMD_WRITE {
                payload.resize(length as usize, 0);
                if !mock_read_exact(&mut theirs, &mut payload) {
                    break;
                }
            }

            if matches!(faults.front(), Some(FaultAction::DropAfterWrite)) && kind == CMD_WRITE {
                faults.pop_front();
                let at = offset as usize;
                disk[at..at + payload.len()].copy_from_slice(&payload);
                // Drop socket after applying write and before sending any reply.
                let _ = theirs.shutdown(Shutdown::Both);
                break;
            }

            let injected = match faults.front() {
                Some(&FaultAction::ErrorOnce { kind: fk, code }) if fk == kind => {
                    faults.pop_front();
                    Some(code)
                }
                _ => None,
            };

            let mut reply = Vec::new();
            reply.extend(SIMPLE_REPLY_MAGIC.to_be_bytes());
            if let Some(code) = injected {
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
    (ours, stats, handle)
}

#[test]
fn a_failed_flush_stays_lost_while_subsequent_writes_and_flushes_still_reach_the_server() {
    for code in [EIO, libc::ENOSPC as u32] {
        let (ours, stats, server) = start_fault_server(
            MockExport::default(),
            vec![0; 64 * 1024],
            vec![FaultAction::ErrorOnce { kind: CMD_FLUSH, code }],
        );
        let img = NbdBackend::connect_image(ours, "win0".into(), false).unwrap();
        let errors = crate::storage::write_errors::DiskErrors::for_machine(code != libc::ENOSPC as u32);
        let img = errors.watch(0, Arc::new(img));
        let data1 = [0xaa; 4096];
        let data2 = [0xbb; 4096];

        // Measured sequence: write / flush(fail) / flush(ok) / write / flush(ok).
        // SAFETY: `data1` is readable for 4096 bytes.
        unsafe { img.writev(0, &[(data1.as_ptr(), data1.len())]) }.unwrap();
        assert_eq!(img.flush().unwrap_err().raw_os_error(), Some(code as i32));
        assert!(errors.space.as_ref().is_none_or(|space| space.reason().is_none()));
        // Second flush succeeds on the wire but must still report lost data.
        assert!(img.flush().is_err(), "sticky error after flush code {code}");
        // Newer writes still work on the healthy stream and later flushes still attempt to sync them.
        // SAFETY: `data2` is readable for 4096 bytes.
        unsafe { img.writev(4096, &[(data2.as_ptr(), data2.len())]) }.unwrap();
        assert!(img.flush().is_err(), "sticky error persists after later write");

        let flush_count = stats.requests.lock().unwrap().iter().filter(|(k, _, _)| *k == CMD_FLUSH).count();
        assert_eq!(flush_count, 3, "every flush still reached the server");
        drop(img);
        let disk = server.join().unwrap();
        assert_eq!(&disk[..4096], &data1);
        assert_eq!(&disk[4096..8192], &data2);
    }
}

#[test]
fn a_failed_flush_stays_lost_on_a_partition() {
    let (ours, stats, server) = start_fault_server(
        MockExport { min_block: 512, ..Default::default() },
        vec![0; 64 * 1024],
        vec![FaultAction::ErrorOnce { kind: CMD_FLUSH, code: EIO }],
    );
    let part = NbdBackend::connect(ours, "part".into()).unwrap();
    assert_eq!(part.flush().unwrap_err().raw_os_error(), Some(EIO as i32));
    part.write_zeroes(0, 512, false).unwrap();
    assert!(!last_flush(&part));
    assert_eq!(stats.requests.lock().unwrap().iter().filter(|(k, _, _)| *k == CMD_FLUSH).count(), 2);
    drop(part);
    server.join().unwrap();
}

#[test]
fn failed_writes_are_counted_even_if_the_guest_retries_successfully() {
    let export = MockExport {
        flags: FLAG_HAS_FLAGS | FLAG_SEND_FLUSH | FLAG_SEND_TRIM | FLAG_SEND_WRITE_ZEROES,
        ..MockExport::default()
    };
    let (ours, _, server) = start_fault_server(
        export,
        vec![0; 64 * 1024],
        vec![
            FaultAction::ErrorOnce { kind: CMD_WRITE, code: libc::ENOSPC as u32 },
            FaultAction::ErrorOnce { kind: CMD_TRIM, code: EIO },
            FaultAction::ErrorOnce { kind: CMD_WRITE_ZEROES, code: EIO },
        ],
    );
    let errors = crate::storage::write_errors::DiskErrors::default();
    let img = NbdBackend::connect_image(ours, "scratch".into(), false).unwrap();
    let disk = errors.watch(3, Arc::new(img));
    let data = [0xcc; 512];
    // SAFETY: data remains readable for the duration of both writes.
    let write = || unsafe { disk.writev(0, &[(data.as_ptr(), data.len())]) };
    assert_eq!(write().unwrap_err().raw_os_error(), Some(libc::ENOSPC));
    write().unwrap();
    assert_eq!(disk.discard(512, 512).unwrap_err().raw_os_error(), Some(libc::EIO));
    assert_eq!(disk.write_zeroes(512, 512, true).unwrap_err().raw_os_error(), Some(libc::EIO));
    assert!(last_flush(disk.as_ref()));
    drop(disk);
    assert_eq!(&server.join().unwrap()[..512], &data);
    assert_eq!(
        serde_json::json!(errors.snapshot()),
        serde_json::json!([
            {"disk": 3, "serial": "scratch", "operation": "write_zeroes", "error": "EIO", "count": 3}
        ])
    );
}

#[test]
fn a_failed_write_does_not_poison_subsequent_flushes_in_image_or_partitions_mode() {
    for code in [EIO, libc::ENOSPC as u32] {
        // 1. Disk image mode: write error is returned to the guest, later flushes still succeed.
        let (ours, stats, server) = start_fault_server(
            MockExport::default(),
            vec![0; 64 * 1024],
            vec![FaultAction::ErrorOnce { kind: CMD_WRITE, code }],
        );
        let img = NbdBackend::connect_image(ours, "win0".into(), false).unwrap();
        let data = [0xcc; 4096];
        // SAFETY: `data` is readable for 4096 bytes.
        let err = unsafe { img.writev(0, &[(data.as_ptr(), data.len())]) }.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(code as i32));
        img.flush().unwrap();
        // SAFETY: `data` is readable for 4096 bytes.
        unsafe { img.writev(4096, &[(data.as_ptr(), data.len())]) }.unwrap();
        img.flush().unwrap();
        assert!(last_flush(&img), "clean shutdown after transient write error {code}");

        let flush_count = stats.requests.lock().unwrap().iter().filter(|(k, _, _)| *k == CMD_FLUSH).count();
        assert_eq!(flush_count, 3);
        drop(img);
        let disk = server.join().unwrap();
        assert_eq!(&disk[4096..8192], &data);

        // 2. A write error on a partition can be retried too.
        let part_export = MockExport { min_block: 512, ..Default::default() };
        let (ours, stats, server) = start_fault_server(
            part_export,
            vec![0; 64 * 1024],
            vec![FaultAction::ErrorOnce { kind: CMD_WRITE, code }],
        );
        let part = NbdBackend::connect(ours, "part".into()).unwrap();
        // SAFETY: `data` is readable for 4096 bytes.
        let err = unsafe { part.writev(0, &[(data.as_ptr(), data.len())]) }.unwrap_err();
        assert_eq!(err.raw_os_error(), Some(code as i32));
        part.flush().unwrap();
        // SAFETY: `data` is readable for 4096 bytes.
        unsafe { part.writev(4096, &[(data.as_ptr(), data.len())]) }.unwrap();
        assert!(last_flush(&part));
        assert_eq!(stats.requests.lock().unwrap().iter().filter(|(k, _, _)| *k == CMD_FLUSH).count(), 2);
        drop(part);
        let disk = server.join().unwrap();
        assert_eq!(&disk[4096..8192], &data);
    }
}

#[test]
fn a_socket_drop_after_write_before_reply_fails_without_retry_or_reconnect() {
    let (ours, stats, server) =
        start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![FaultAction::DropAfterWrite]);
    let img = NbdBackend::connect_image(ours, "win0".into(), false).unwrap();
    let errors = crate::storage::write_errors::DiskErrors::default();
    let img = errors.watch(0, Arc::new(img));
    let data = [0xdd; 4096];
    // SAFETY: `data` is readable for 4096 bytes.
    assert!(unsafe { img.writev(0, &[(data.as_ptr(), data.len())]) }.is_err());
    assert_eq!(serde_json::json!(errors.snapshot())[0]["count"], 1);

    // Subsequent calls fail immediately with BrokenPipe and never retry.
    assert_eq!(img.flush().unwrap_err().kind(), io::ErrorKind::BrokenPipe);
    // SAFETY: `data` is readable.
    assert_eq!(
        unsafe { img.writev(4096, &[(data.as_ptr(), data.len())]) }.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    let mut back = [0u8; 4096];
    // SAFETY: `back` is writable.
    assert_eq!(
        unsafe { img.readv(0, &mut [(back.as_mut_ptr(), back.len())]) }.unwrap_err().kind(),
        io::ErrorKind::BrokenPipe
    );
    assert_eq!(stats.requests.lock().unwrap().len(), 1, "write was sent once and never retried");
    assert_eq!(
        serde_json::json!(errors.snapshot()),
        serde_json::json!([
            {"disk": 0, "serial": "win0", "operation": "write", "error": "BrokenPipe", "count": 2}
        ])
    );
    drop(img);
    let _ = server.join();
}

const LOST_CHILD_ENV: &str = "GUESTHOUSE_VMM_TEST_NBD_LOST";

#[test]
fn child_nbd_last_saves_exits_74_on_lost_state() {
    let Some(case) = std::env::var_os(LOST_CHILD_ENV) else { return };
    let fault = match case.to_str().unwrap() {
        "flush_eio" => FaultAction::ErrorOnce { kind: CMD_FLUSH, code: EIO },
        "drop_write" => FaultAction::DropAfterWrite,
        other => panic!("unknown case {other}"),
    };
    let (ours, _stats, _server) = start_fault_server(MockExport::default(), vec![0; 64 * 1024], vec![fault]);
    let img = Arc::new(NbdBackend::connect_image(ours, "win0".into(), false).unwrap());
    let data = [0xee; 4096];
    // SAFETY: `data` is readable for 4096 bytes.
    let _ = unsafe { img.writev(0, &[(data.as_ptr(), data.len())]) };
    let _ = img.flush();

    let disk_save: Save = ("NVMe disk 0".into(), Box::new(move || last_flush(img.as_ref())));
    let saves = LastSaves::new(vec![disk_save]).unwrap();
    saves.vcpus_have_ended();
    saves.wait();
}

#[test]
fn a_lost_nbd_flush_or_socket_drop_causes_last_saves_to_exit_74() {
    for case in ["flush_eio", "drop_write"] {
        let child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::nbd::tests::child_nbd_last_saves_exits_74_on_lost_state",
                "--nocapture",
            ])
            .env(LOST_CHILD_ENV, case)
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(EXIT_NOT_SAVED), "{case}");
        let stderr = String::from_utf8_lossy(&child.stderr);
        assert!(stderr.contains("gave up on NVMe disk 0 "), "{case}: {stderr}");
    }
}

/// Gate holding a mock server thread until dropped so tests never leak blocked threads.
#[derive(Default)]
struct ReleaseGate {
    released: Mutex<bool>,
    cv: Condvar,
}

impl ReleaseGate {
    fn wait(&self) {
        let g = self.released.lock().unwrap();
        drop(self.cv.wait_while(g, |done| !*done).unwrap());
    }

    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.cv.notify_all();
    }
}

#[test]
fn inherited_nonblocking_and_socket_timeouts_are_cleared_on_connect() {
    // 1. Non-blocking socket (such as Python's `socket.settimeout(...)`) must work in image mode.
    let (ours, _stats, srv) = start_mock_image_server(MockExport::default(), vec![0x6b; 64 * 1024]);
    ours.set_nonblocking(true).unwrap();
    let img = NbdBackend::connect_image(ours, "nonblock".into(), false).unwrap();
    let mut back = [0u8; 512];
    // SAFETY: `back` is writable for 512 bytes.
    unsafe { img.readv(0, &mut [(back.as_mut_ptr(), 512)]) }.unwrap();
    assert_eq!(back, [0x6b; 512]);
    img.flush().unwrap();
    drop(img);
    let _ = srv.join();

    // 2. Inherited SO_RCVTIMEO / SO_SNDTIMEO must not kill an idle reader thread in image mode.
    let (ours, _stats, srv) = start_mock_image_server(MockExport::default(), vec![0x7c; 64 * 1024]);
    ours.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    ours.set_write_timeout(Some(Duration::from_millis(20))).unwrap();
    let img = NbdBackend::connect_image(ours, "so-timeo".into(), false).unwrap();
    // Start the reader thread, then idle longer than the inherited 20 ms SO_RCVTIMEO.
    img.flush().unwrap();
    thread::sleep(Duration::from_millis(60));
    // SAFETY: `back` is writable for 512 bytes.
    unsafe { img.readv(512, &mut [(back.as_mut_ptr(), 512)]) }.unwrap();
    assert_eq!(back, [0x7c; 512]);
    drop(img);
    let _ = srv.join();

    // 3. Partitions mode also clears inherited O_NONBLOCK and socket timeouts.
    let (_disk, srv_stream, client_stream) = {
        let bytes = Mutex::new(vec![0x5a; (BLOCKS * 512) as usize]);
        let disk = Arc::new(Disk { block: 512, bytes, flushes: Mutex::new(0) });
        let (ours, theirs) = UnixStream::pair().unwrap();
        let serving = disk.clone();
        let server =
            thread::spawn(move || serve(theirs.try_clone().unwrap(), theirs, serving.as_ref()).unwrap());
        (disk, server, ours)
    };
    client_stream.set_nonblocking(true).unwrap();
    client_stream.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
    client_stream.set_write_timeout(Some(Duration::from_millis(20))).unwrap();
    let part = NbdBackend::connect(client_stream, "part-nb".into()).unwrap();
    thread::sleep(Duration::from_millis(40));
    // SAFETY: `back` is writable for 512 bytes.
    unsafe { part.readv(0, &mut [(back.as_mut_ptr(), 512)]) }.unwrap();
    assert_eq!(back, [0x5a; 512]);
    drop(part);
    assert_eq!(srv_stream.join().unwrap(), Ended::Done);
}

#[test]
fn disk_full_over_nbd_retries_on_the_same_image_connection() {
    use crate::storage::held_disk::until;
    use crate::storage::write_errors::{DiskErrors, space_tests::write};
    let (ours, stats, server) = start_fault_server(
        MockExport::default(),
        vec![0; 64 * 1024],
        vec![FaultAction::ErrorOnce { kind: CMD_WRITE, code: libc::ENOSPC as u32 }],
    );
    let img = NbdBackend::connect_image(ours, "scratch".into(), false).unwrap();
    let errors = DiskErrors::for_machine(true);
    let disk = errors.watch(0, Arc::new(img));
    let space = errors.space.unwrap();
    let _watch = space.watch(|| true).unwrap();
    let writing = thread::spawn(move || write(disk.as_ref(), 0x31));
    until("NBD full", || space.parked());
    assert_eq!(stats.requests.lock().unwrap().len(), 1);
    space.continue_with(false, || Ok(()), || ()).unwrap();
    writing.join().unwrap().unwrap();
    assert_eq!(server.join().unwrap()[..4096], [0x31; 4096]);
}

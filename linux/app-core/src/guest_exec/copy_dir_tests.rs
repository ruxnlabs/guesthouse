//! Host-side tests for recursive directory copy (`run_cp_put_dir` and `run_cp_get_dir`), feature
//! negotiation, PAX validation, overwrite protection, cancellation cleanup, and single-file parity.

use crate::guest_exec::client::Timing;
use crate::guest_exec::connect::{ConnectError, GuestConnector, GuestPathStyle, GuestStream, WireMode};
use crate::guest_exec::copy::CpOptions;
use crate::guest_exec::copy_dir::{run_cp_get_dir, run_cp_put_dir};
use crate::guest_exec::copy_dir_fs::{
    AnchoredDirSink, DirPackReader, DirTransferProblem, dir_state_snapshot, new_shared_dir_state,
    open_local_source_dir,
};
use crate::guest_exec::copy_fs::{AnchoredDir, CpSink, FOLDER_UNSUPPORTED_MESSAGE};
use crate::guest_exec::copy_stage::CommitGate;
use crate::guest_exec::promise::{NO_CP_DIR, NO_CP_DIR_V1, OLD_BROKER_CP_DIR};
use crate::guest_exec::{run_cp_get, run_cp_put};
use crate::testing::Scratch;
use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::pax::{PaxLimits, PaxUnpacker, PaxWriter, TAR_BLOCK_SIZE, encode_entry_headers};
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, FEATURE_CP_DIR, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_cp_result_v2,
};
use guesthouse_guest_exec::{CpResultPayload, ExecError, Frame, FrameType, MAX_PAYLOAD_LEN, encode_frame};
use rustix::fs::{CWD, FileType, Mode, mknodat};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn quick_options() -> CpOptions {
    CpOptions {
        timing: Timing {
            hello: Duration::from_secs(2),
            late: Duration::from_millis(200),
            after_cancel: Duration::from_millis(500),
            look: Duration::from_millis(10),
            write: Duration::from_secs(2),
        },
        put_cancel_wait: Some(Duration::from_millis(500)),
        ..CpOptions::default()
    }
}

struct MockV2End {
    stream: UnixStream,
    decoder: V2FrameDecoder,
    pending: Vec<u8>,
}

impl MockV2End {
    fn new(stream: UnixStream) -> Self {
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
        Self { stream, decoder: V2FrameDecoder::new(), pending: Vec::new() }
    }

    fn read_frame(&mut self) -> Option<Frame> {
        loop {
            let mut left = &self.pending[..];
            if let Some(frame) = self.decoder.next_frame(&mut left).ok()? {
                self.pending = left.to_vec();
                return Some(frame);
            }
            self.pending = left.to_vec();
            let mut buf = [0u8; 8192];
            match self.stream.read(&mut buf) {
                Ok(0) | Err(_) => return None,
                Ok(n) => self.pending.extend_from_slice(&buf[..n]),
            }
        }
    }

    fn send(&mut self, kind: FrameType, sid: u32, payload: &[u8]) {
        let raw = encode_frame(kind, sid, payload).unwrap();
        let _ = self.stream.write_all(&raw);
        let _ = self.stream.flush();
    }

    fn answer_hello(&mut self, features: &[&str]) {
        let frame = self.read_frame().expect("expected client HELLO");
        assert_eq!((frame.kind, frame.stream_id), (FrameType::Hello, CONNECTION_STREAM));
        let hello = HelloV2 {
            version: 2,
            features: features.iter().map(|&f| f.to_owned()).collect(),
            max_streams: 32,
            initial_window: DEFAULT_INITIAL_WINDOW,
            session: None,
        };
        self.send(FrameType::Hello, CONNECTION_STREAM, &hello.encode().unwrap());
    }

    fn read_open(&mut self) -> OpenRequestV2 {
        let frame = self.read_frame().expect("expected OPEN");
        assert_eq!((frame.kind, frame.stream_id), (FrameType::Open, CLIENT_STREAM_ID));
        serde_json::from_slice(&frame.payload).unwrap()
    }
}

struct OneShotV2Connector {
    stream: Mutex<Option<UnixStream>>,
    style: GuestPathStyle,
    mode: WireMode,
}

impl OneShotV2Connector {
    fn pair(style: GuestPathStyle) -> (Self, MockV2End) {
        let (a, b) = UnixStream::pair().unwrap();
        (Self { stream: Mutex::new(Some(a)), style, mode: WireMode::V2Broker }, MockV2End::new(b))
    }

    fn v1() -> Self {
        Self { stream: Mutex::new(None), style: GuestPathStyle::Posix, mode: WireMode::V1Direct }
    }
}

impl GuestConnector for OneShotV2Connector {
    fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
        let stream =
            self.stream.lock().unwrap().take().ok_or_else(|| ConnectError {
                error: ExecError::AgentUnreachable,
                message: "consumed".into(),
            })?;
        Ok(Box::new(stream))
    }

    fn path_style(&self) -> GuestPathStyle {
        self.style
    }

    fn wire_mode(&self) -> WireMode {
        self.mode
    }
}

fn has_temp_entries(dir: &Path) -> bool {
    fs::read_dir(dir)
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().starts_with(".gh-cp-"))
}

#[test]
fn put_and_get_dir_round_trip_nested_empty_utf8_long_names_and_readonly_dir() {
    let scratch = Scratch::new();
    let src = scratch.path("src");
    let long_file = "l".repeat(175);
    let deep_long_dir = format!("{}/{}", "segment_a_".repeat(10), "segment_b_".repeat(10));
    assert!(deep_long_dir.len() > 200);
    let deep_long_file = format!("{deep_long_dir}/{}.bin", "payload_".repeat(15));
    assert!(deep_long_file.len() > 260);

    fs::create_dir_all(src.join("empty_dir")).unwrap();
    fs::create_dir_all(src.join("nested/empty_child")).unwrap();
    fs::create_dir_all(src.join("readonly_dir")).unwrap();
    fs::create_dir_all(src.join(&deep_long_dir)).unwrap();
    fs::write(src.join("zero.txt"), b"").unwrap();
    fs::write(src.join("nested/Übung.txt"), b"hallo welt").unwrap();
    fs::write(src.join("readonly_dir/fixed.txt"), b"ro-data").unwrap();
    let binary: Vec<u8> = (0..140_000).map(|i| ((i * 31) & 0xFF) as u8).collect();
    fs::write(src.join(&long_file), b"long-name-content").unwrap();
    fs::write(src.join(&deep_long_file), &binary).unwrap();
    fs::set_permissions(src.join("nested/Übung.txt"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::set_permissions(src.join("readonly_dir"), fs::Permissions::from_mode(0o555)).unwrap();

    // 1. Upload (`run_cp_put_dir`) -> capture PAX tar stream on mock guest.
    let (put_conn, mut put_guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let captured_srv = captured.clone();
    let put_server = thread::spawn(move || {
        put_guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let req = put_guest.read_open();
        assert_eq!(
            req,
            OpenRequestV2::CpIn { path: "/guest/dst".into(), mode: None, size: None, recursive: true }
        );
        let mut archive = Vec::new();
        loop {
            let frame = put_guest.read_frame().unwrap();
            assert_eq!(frame.kind, FrameType::Data);
            if frame.payload.is_empty() {
                break;
            }
            archive.extend_from_slice(&frame.payload);
        }
        // Validate archive on mock guest using PaxUnpacker to confirm exact stats.
        let mut counter = PaxUnpacker::new(CountOnlyHandler, PaxLimits::default());
        counter.feed(&archive).unwrap();
        let (_, stats) = counter.finish().unwrap();
        *captured_srv.lock().unwrap() = archive;
        let ok = encode_cp_result_v2(&CpResultPayload {
            files: stats.files,
            bytes: stats.bytes,
            ..Default::default()
        })
        .unwrap();
        put_guest.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let put_res = run_cp_put_dir(&put_conn, src.to_str().unwrap(), "/guest/dst", &quick_options());
    // Restore write bit so Scratch Drop can remove src cleanly.
    fs::set_permissions(src.join("readonly_dir"), fs::Permissions::from_mode(0o755)).unwrap();
    put_server.join().unwrap();

    let expected_bytes = 10 + 7 + 17 + binary.len() as u64;
    assert_eq!(put_res.error, None, "{put_res:?}");
    assert_eq!((put_res.files, put_res.bytes), (5, expected_bytes));

    // 2. Download (`run_cp_get_dir`) the exact captured PAX tar back to a fresh destination!
    let dst = scratch.path("roundtrip_dst");
    let archive_out = captured.lock().unwrap().clone();
    let (get_conn, mut get_guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let get_server = thread::spawn(move || {
        get_guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let req = get_guest.read_open();
        assert_eq!(req, OpenRequestV2::CpOut { path: "/guest/dst".into(), recursive: true });
        for chunk in archive_out.chunks(MAX_PAYLOAD_LEN / 3) {
            get_guest.send(FrameType::Data, CLIENT_STREAM_ID, chunk);
        }
        get_guest.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
        let ok =
            encode_cp_result_v2(&CpResultPayload { files: 5, bytes: expected_bytes, ..Default::default() })
                .unwrap();
        get_guest.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let get_res = run_cp_get_dir(&get_conn, "/guest/dst", dst.to_str().unwrap(), &quick_options());
    get_server.join().unwrap();

    assert_eq!(get_res.error, None, "{get_res:?}");
    assert_eq!((get_res.files, get_res.bytes), (5, expected_bytes));
    assert!(!has_temp_entries(scratch.root()));
    assert!(dst.join("empty_dir").is_dir());
    assert!(dst.join("nested/empty_child").is_dir());
    assert_eq!(fs::read(dst.join("zero.txt")).unwrap(), b"");
    assert_eq!(fs::read(dst.join("nested/Übung.txt")).unwrap(), b"hallo welt");
    assert_eq!(fs::metadata(dst.join("nested/Übung.txt")).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read(dst.join("readonly_dir/fixed.txt")).unwrap(), b"ro-data");
    assert_eq!(fs::metadata(dst.join("readonly_dir")).unwrap().permissions().mode() & 0o777, 0o555);
    assert_eq!(fs::read(dst.join(&long_file)).unwrap(), b"long-name-content");
    assert_eq!(fs::read(dst.join(&deep_long_file)).unwrap(), binary);
    fs::set_permissions(dst.join("readonly_dir"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn empty_root_directory_round_trips_cleanly() {
    let scratch = Scratch::new();
    let src = scratch.path("empty_src");
    fs::create_dir_all(&src).unwrap();
    let dst = scratch.path("empty_dst");

    let (put_conn, mut put_guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let cap = captured.clone();
    let srv = thread::spawn(move || {
        put_guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let _ = put_guest.read_open();
        let mut archive = Vec::new();
        loop {
            let f = put_guest.read_frame().unwrap();
            if f.payload.is_empty() {
                break;
            }
            archive.extend_from_slice(&f.payload);
        }
        assert_eq!(archive.len(), TAR_BLOCK_SIZE * 2);
        *cap.lock().unwrap() = archive;
        let ok = encode_cp_result_v2(&CpResultPayload { files: 0, bytes: 0, ..Default::default() }).unwrap();
        put_guest.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let res = run_cp_put_dir(&put_conn, src.to_str().unwrap(), "/guest/empty", &quick_options());
    srv.join().unwrap();
    assert_eq!((res.error, res.files, res.bytes), (None, 0, 0));

    let archive = captured.lock().unwrap().clone();
    let (get_conn, mut get_guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        get_guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let _ = get_guest.read_open();
        get_guest.send(FrameType::Data, CLIENT_STREAM_ID, &archive);
        get_guest.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
        let ok = encode_cp_result_v2(&CpResultPayload { files: 0, bytes: 0, ..Default::default() }).unwrap();
        get_guest.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let res = run_cp_get_dir(&get_conn, "/guest/empty", dst.to_str().unwrap(), &quick_options());
    srv.join().unwrap();
    assert_eq!((res.error, res.files, res.bytes), (None, 0, 0));
    assert!(dst.is_dir());
    assert_eq!(fs::read_dir(&dst).unwrap().count(), 0);
}

#[test]
fn older_guest_older_broker_and_v1_transport_fail_clearly_without_sending_open() {
    let scratch = Scratch::new();
    let src = scratch.path("src");
    fs::create_dir_all(&src).unwrap();

    // 1. V1 direct transport fails before connecting.
    let v1 = OneShotV2Connector::v1();
    let res = run_cp_put_dir(&v1, src.to_str().unwrap(), "/guest/dst", &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.message.as_deref(), Some(NO_CP_DIR_V1));
    let res = run_cp_get_dir(&v1, "/guest/src", scratch.path("v1_dst").to_str().unwrap(), &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.message.as_deref(), Some(NO_CP_DIR_V1));

    // 2. Older guest without `cp_dir` in HELLO never receives OPEN.
    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        guest.answer_hello(&["exec", "cp_in", "cp_out", "exec_unprivileged", "exec_desktop"]);
        assert!(guest.read_frame().is_none(), "OPEN must not be sent to older guest");
    });
    let res = run_cp_put_dir(&conn, src.to_str().unwrap(), "/guest/dst", &quick_options());
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.message.as_deref(), Some(NO_CP_DIR));

    // 3. Older broker that closes on client HELLO returns OLD_BROKER_CP_DIR.
    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        let hello = guest.read_frame().unwrap();
        assert_eq!(hello.kind, FrameType::Hello);
        drop(guest);
    });
    let res =
        run_cp_get_dir(&conn, "/guest/src", scratch.path("old_broker").to_str().unwrap(), &quick_options());
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.message.as_deref(), Some(OLD_BROKER_CP_DIR));
}

#[test]
fn refuses_overwrites_existing_targets_symlinks_and_special_files() {
    let scratch = Scratch::new();
    let existing_file = scratch.write("existing_file", b"keep");
    let existing_dir = scratch.path("existing_dir");
    fs::create_dir_all(existing_dir.join("mydir")).unwrap();
    fs::write(existing_dir.join("mydir/precious.txt"), b"do not touch").unwrap();

    // Destination is existing regular file -> refused before connecting.
    let v1 = OneShotV2Connector::v1();
    let res = run_cp_get_dir(&v1, "/guest/mydir", existing_file.to_str().unwrap(), &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(fs::read(&existing_file).unwrap(), b"keep");

    // Destination is existing dir whose child `mydir` already exists -> refused!
    let res = run_cp_get_dir(&v1, "/guest/mydir", existing_dir.to_str().unwrap(), &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert!(res.message.as_deref().unwrap_or("").contains("already exists"), "{res:?}");
    assert_eq!(fs::read(existing_dir.join("mydir/precious.txt")).unwrap(), b"do not touch");

    // Source is regular file with -r -> refused.
    let res = run_cp_put_dir(&v1, existing_file.to_str().unwrap(), "/guest/out", &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert!(res.message.as_deref().unwrap_or("").contains("omit -r"), "{res:?}");

    // Single-file cp on directory still refuses with updated message.
    let res = run_cp_put(&v1, existing_dir.to_str().unwrap(), "/guest/out", &quick_options());
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.message.as_deref(), Some(FOLDER_UNSUPPORTED_MESSAGE));

    // Nested symlink inside source dir -> refused during pack with skipped path.
    let sym_src = scratch.path("sym_src");
    fs::create_dir_all(&sym_src).unwrap();
    symlink("/etc/passwd", sym_src.join("bad_link")).unwrap();
    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let _ = guest.read_open();
        while let Some(frame) = guest.read_frame() {
            if frame.kind == FrameType::Cancel {
                break;
            }
        }
        let cancelled = encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some("cancelled".into()),
            ..Default::default()
        })
        .unwrap();
        guest.send(FrameType::Result, CLIENT_STREAM_ID, &cancelled);
    });
    let res = run_cp_put_dir(&conn, sym_src.to_str().unwrap(), "/guest/out", &quick_options());
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert_eq!(res.skipped, vec!["bad_link"]);

    // Special file (FIFO) inside source dir -> refused during pack.
    let fifo_src = scratch.path("fifo_src");
    fs::create_dir_all(&fifo_src).unwrap();
    mknodat(CWD, fifo_src.join("pipe"), FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let opened = open_local_source_dir(fifo_src.to_str().unwrap()).unwrap();
    let mut packer = DirPackReader::new(opened.dir_fd, PaxLimits::default(), new_shared_dir_state()).unwrap();
    let mut sink = Vec::new();
    let err = packer.read_to_end(&mut sink).unwrap_err();
    assert!(err.to_string().contains("non-regular"), "{err}");
}

#[test]
fn evil_archive_and_cancel_leave_zero_staging_dirs_behind() {
    let scratch = Scratch::new();
    let parent_path = scratch.path("dest_parent");
    fs::create_dir_all(&parent_path).unwrap();

    // 1. Archive with valid file + readonly dir followed by a traversal entry (`../escape`):
    //    must fail cleanly and remove `.gh-cp-*.tmp` including the readonly subdir!
    let mut evil = Vec::new();
    evil.extend_from_slice(&encode_entry_headers("ro", true, 0, 0o555, true).unwrap());
    evil.extend_from_slice(&encode_entry_headers("ro/ok.txt", false, 2, 0o644, true).unwrap());
    evil.extend_from_slice(b"hi");
    evil.resize(evil.len() + (TAR_BLOCK_SIZE - 2), 0);
    // Craft a raw ustar header with "../escape" to bypass encoder validation.
    let mut bad_hdr = [0u8; TAR_BLOCK_SIZE];
    bad_hdr[..9].copy_from_slice(b"../escape");
    bad_hdr[100..108].copy_from_slice(b"0000644\0");
    bad_hdr[108..116].copy_from_slice(b"0000000\0");
    bad_hdr[116..124].copy_from_slice(b"0000000\0");
    bad_hdr[124..136].copy_from_slice(b"00000000000\0");
    bad_hdr[136..148].copy_from_slice(b"00000000000\0");
    bad_hdr[148..156].fill(b' ');
    bad_hdr[156] = b'0';
    bad_hdr[257..263].copy_from_slice(b"ustar\0");
    bad_hdr[263..265].copy_from_slice(b"00");
    let sum: u32 = bad_hdr.iter().map(|&b| u32::from(b)).sum();
    bad_hdr[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    evil.extend_from_slice(&bad_hdr);
    evil.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);

    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let _ = guest.read_open();
        guest.send(FrameType::Data, CLIENT_STREAM_ID, &evil);
        guest.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
        let _ = guest.read_frame(); // CANCEL
        let cancelled =
            encode_cp_result_v2(&CpResultPayload { error: Some(ExecError::Cancelled), ..Default::default() })
                .unwrap();
        guest.send(FrameType::Result, CLIENT_STREAM_ID, &cancelled);
    });
    let dst = parent_path.join("out_evil");
    let res = run_cp_get_dir(&conn, "/guest/evil", dst.to_str().unwrap(), &quick_options());
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::StartFailed));
    assert!(!dst.exists());
    assert!(!has_temp_entries(&parent_path));

    // 2. Cancellation mid-download cleans up staging directory completely.
    let mut partial = PaxWriter::new(Vec::new(), PaxLimits::default());
    partial.write_dir("sub", 0o555).unwrap();
    partial.begin_file("sub/a.bin", 4096, 0o644).unwrap();
    partial.write_file_chunk(&[b'A'; 4096]).unwrap();
    partial.end_file().unwrap();
    let (partial_bytes, _) = partial.finish().unwrap();

    let opts = quick_options();
    let cancel = opts.cancel.clone();
    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        guest.answer_hello(&["exec", "cp_in", "cp_out", FEATURE_CP_DIR]);
        let _ = guest.read_open();
        guest.send(FrameType::Data, CLIENT_STREAM_ID, &partial_bytes[..1024]);
        cancel.store(true, Ordering::Release);
        while let Some(frame) = guest.read_frame() {
            if frame.kind == FrameType::Cancel {
                break;
            }
        }
        let cancelled = encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::Cancelled),
            message: Some("cancelled".into()),
            ..Default::default()
        })
        .unwrap();
        guest.send(FrameType::Result, CLIENT_STREAM_ID, &cancelled);
    });
    let dst_cancel = parent_path.join("out_cancel");
    let res = run_cp_get_dir(&conn, "/guest/partial", dst_cancel.to_str().unwrap(), &opts);
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::Cancelled));
    assert!(!dst_cancel.exists());
    assert!(!has_temp_entries(&parent_path));

    // 3. Direct sink commit refuses RENAME_NOREPLACE race if target appeared before commit.
    let race_dst = parent_path.join("race_target");
    let parent_anchor = AnchoredDir::open(&parent_path).unwrap();
    let mut sink = AnchoredDirSink::new(
        parent_anchor,
        "race_target".into(),
        PaxLimits::default(),
        new_shared_dir_state(),
    );
    sink.write_chunk(&[0u8; TAR_BLOCK_SIZE * 2]).unwrap();
    sink.prepare().unwrap();
    fs::create_dir(&race_dst).unwrap();
    let gate = CommitGate::new();
    let err = sink.commit(&|| false, &gate).unwrap_err();
    assert!(format!("{err:?}").contains("already exists"), "{err:?}");
    drop(sink);
    assert!(!has_temp_entries(&parent_path));
}

#[test]
fn single_file_v2_cp_remains_unchanged_without_recursive_flag() {
    let scratch = Scratch::new();
    let dst = scratch.path("single.txt");
    let (conn, mut guest) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = thread::spawn(move || {
        // Note: single-file cp sends OPEN directly without HELLO!
        let req = guest.read_open();
        assert_eq!(req, OpenRequestV2::CpOut { path: "/guest/single.txt".into(), recursive: false });
        guest.send(FrameType::Data, CLIENT_STREAM_ID, b"plain");
        guest.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
        let ok = encode_cp_result_v2(&CpResultPayload { files: 1, bytes: 5, ..Default::default() }).unwrap();
        guest.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let res = run_cp_get(&conn, "/guest/single.txt", dst.to_str().unwrap(), &quick_options());
    srv.join().unwrap();
    assert_eq!((res.error, res.files, res.bytes), (None, 1, 5));
    assert_eq!(fs::read(&dst).unwrap(), b"plain");
}

struct CountOnlyHandler;

impl guesthouse_guest_exec::pax::PaxEntryHandler for CountOnlyHandler {
    fn on_dir(
        &mut self,
        _components: &[&str],
        _mode: u32,
    ) -> Result<(), guesthouse_guest_exec::pax::PaxError> {
        Ok(())
    }

    fn begin_file(
        &mut self,
        _components: &[&str],
        _size: u64,
        _mode: u32,
    ) -> Result<(), guesthouse_guest_exec::pax::PaxError> {
        Ok(())
    }

    fn write_file_chunk(&mut self, _bytes: &[u8]) -> Result<(), guesthouse_guest_exec::pax::PaxError> {
        Ok(())
    }

    fn end_file(&mut self) -> Result<(), guesthouse_guest_exec::pax::PaxError> {
        Ok(())
    }
}

#[test]
fn host_cleanup_removes_nonempty_mode_000_staged_directory_on_publish_failure() {
    let scratch = Scratch::new();
    let out_parent = scratch.path("stage-parent");
    fs::create_dir_all(&out_parent).unwrap();
    let anchor = AnchoredDir::open_parent(&out_parent).unwrap();
    let state = new_shared_dir_state();
    let gate = CommitGate::new();

    // Archive has an explicit mode-000 directory containing a file inside it.
    let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
    writer.write_dir("locked", 0o000).unwrap();
    writer.begin_file("locked/secret.txt", 4, 0o600).unwrap();
    writer.write_file_chunk(b"data").unwrap();
    writer.end_file().unwrap();
    let (tar, _) = writer.finish().unwrap();

    let mut sink = AnchoredDirSink::new(anchor, "final-dir".into(), PaxLimits::default(), state);
    sink.set_gate(gate.clone());
    sink.write_chunk(&tar).unwrap();
    sink.prepare().unwrap();

    // Simulate a late cancellation right after apply_dir_modes_and_sync (by cancelling via is_cancelled
    // on the second check after apply_dir_modes_and_sync runs).
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let cancel_after_chmod = || calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= 1;
    let commit_err = sink.commit(&cancel_after_chmod, &gate);
    assert!(commit_err.is_err(), "commit must fail on late cancellation");
    drop(sink);

    // Staging directory with non-empty mode-000 child must be completely removed.
    let left: Vec<_> = fs::read_dir(&out_parent).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert!(left.is_empty(), "expected empty parent dir after mode-000 cleanup, found {left:?}");
}

#[test]
fn host_packer_bounds_source_enumeration_and_matches_depth_127_128_129_boundaries() {
    let scratch = Scratch::new();

    // 1. Bounded enumeration: 12 files with max_entries = 5 fails lazily inside read(), not new().
    let many_dir = scratch.path("many");
    fs::create_dir_all(&many_dir).unwrap();
    for i in 0..12 {
        fs::write(many_dir.join(format!("f{i:02}.txt")), b"x").unwrap();
    }
    let opened = open_local_source_dir(many_dir.to_str().unwrap()).unwrap();
    let state = new_shared_dir_state();
    let limits = PaxLimits { max_entries: 5, ..PaxLimits::default() };
    let mut reader = DirPackReader::new(opened.dir_fd, limits, state.clone()).unwrap();
    let mut out = Vec::new();
    assert!(reader.read_to_end(&mut out).is_err());
    assert!(matches!(dir_state_snapshot(&state).1, Some(DirTransferProblem::EntryLimit(_))));

    // 2. Depth boundary: empty dir at depth 127 & 128 succeeds; depth 129 is rejected.
    let max_depth = guesthouse_guest_exec::pax::MAX_DIR_DEPTH;
    for (depth, should_pass) in [(max_depth - 1, true), (max_depth, true), (max_depth + 1, false)] {
        let root = scratch.path(&format!("depth-{depth}"));
        let mut deep = root.clone();
        for i in 0..depth {
            deep.push(format!("d{i}"));
        }
        fs::create_dir_all(&deep).unwrap();
        let opened = open_local_source_dir(root.to_str().unwrap()).unwrap();
        let state = new_shared_dir_state();
        let mut reader = DirPackReader::new(opened.dir_fd, PaxLimits::default(), state.clone()).unwrap();
        let mut tar = Vec::new();
        let read_res = reader.read_to_end(&mut tar);
        if should_pass {
            read_res.unwrap_or_else(|e| panic!("depth {depth} should succeed: {e}"));
            let mut unpacker = PaxUnpacker::new(CountOnlyHandler, PaxLimits::default());
            unpacker.feed(&tar).unwrap();
            let (_, stats) = unpacker.finish().unwrap();
            assert_eq!(stats.dirs, depth as u64);
        } else {
            assert!(read_res.is_err(), "depth {depth} must be rejected");
            assert!(matches!(dir_state_snapshot(&state).1, Some(DirTransferProblem::PolicyViolation(_))));
        }
    }
}

#[test]
fn recursive_wait_retries_until_connector_transitions_from_unavailable_to_v2() {
    struct UpgradingConnector {
        tries: std::sync::atomic::AtomicUsize,
        v2_stream: std::sync::Mutex<Option<std::os::unix::net::UnixStream>>,
    }

    impl GuestConnector for UpgradingConnector {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let stream = self.v2_stream.lock().unwrap().take().expect("v2 stream available on retry");
            Ok(Box::new(stream))
        }

        fn connect_v2(&self, refusal: &'static str) -> Result<Box<dyn GuestStream>, ConnectError> {
            if self.tries.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0 {
                return Err(ConnectError { error: ExecError::AgentUnreachable, message: refusal.into() });
            }
            self.connect()
        }

        fn wire_mode(&self) -> WireMode {
            if self.tries.load(std::sync::atomic::Ordering::Acquire) == 0 {
                WireMode::V1Direct
            } else {
                WireMode::V2Broker
            }
        }

        fn may_come(&self, error: ExecError) -> bool {
            error == ExecError::AgentUnreachable
        }
    }

    let scratch = Scratch::new();
    let dst = scratch.path("waited-dir");
    let (client_stream, server_stream) = std::os::unix::net::UnixStream::pair().unwrap();
    let connector = UpgradingConnector {
        tries: std::sync::atomic::AtomicUsize::new(0),
        v2_stream: std::sync::Mutex::new(Some(client_stream)),
    };
    let srv = std::thread::spawn(move || {
        let mut peer = MockV2End::new(server_stream);
        peer.answer_hello(&["exec", "cp", FEATURE_CP_DIR]);
        let req = peer.read_open();
        assert_eq!(req, OpenRequestV2::CpOut { path: "/guest/waited".into(), recursive: true });
        let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
        writer.begin_file("ok.txt", 2, 0o644).unwrap();
        writer.write_file_chunk(b"ok").unwrap();
        writer.end_file().unwrap();
        let (tar, _) = writer.finish().unwrap();
        peer.send(FrameType::Data, CLIENT_STREAM_ID, &tar);
        peer.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
        let ok = encode_cp_result_v2(&CpResultPayload { files: 1, bytes: 2, ..Default::default() }).unwrap();
        peer.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
    });
    let mut opts = quick_options();
    opts.wait = Some(std::time::Duration::from_secs(5));
    let res = run_cp_get_dir(&connector, "/guest/waited", dst.to_str().unwrap(), &opts);
    srv.join().unwrap();
    assert_eq!((res.error, res.files, res.bytes), (None, 1, 2), "{res:?}");
    assert_eq!(fs::read(dst.join("ok.txt")).unwrap(), b"ok");
    assert_eq!(connector.tries.load(std::sync::atomic::Ordering::Acquire), 2);
}

/// On recursive `cp_out`, once even the first directory entry (no regular-file bytes yet) arrived
/// before cancel+refusal, the client must never claim "Nothing was started." and must leave no target.
#[test]
fn recursive_cp_out_after_first_entry_never_claims_nothing_was_started() {
    let scratch = Scratch::new();
    let dst = scratch.path("partial-dir");
    let opts = quick_options();
    let cancel = opts.cancel.clone();
    let (connector, mut peer) = OneShotV2Connector::pair(GuestPathStyle::Posix);
    let srv = std::thread::spawn(move || {
        peer.answer_hello(&["exec", "cp", FEATURE_CP_DIR]);
        let req = peer.read_open();
        assert_eq!(req, OpenRequestV2::CpOut { path: "/guest/dir".into(), recursive: true });
        // Send only a first empty-directory tar entry (zero regular files / zero file bytes), then cancel.
        let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
        writer.write_dir("empty-sub", 0o755).unwrap();
        let (first_entry, _) = writer.finish().unwrap();
        // Send only the first 512-byte directory header so EOF is not reached.
        peer.send(FrameType::Data, CLIENT_STREAM_ID, &first_entry[..512]);
        cancel.store(true, std::sync::atomic::Ordering::Release);
        let cancel_frame = peer.read_frame().expect("expected CANCEL");
        assert_eq!(cancel_frame.kind, FrameType::Cancel);
        let refusal = encode_cp_result_v2(&CpResultPayload {
            error: Some(ExecError::AgentUnreachable),
            ..Default::default()
        })
        .unwrap();
        peer.send(FrameType::Result, CLIENT_STREAM_ID, &refusal);
    });
    let res = run_cp_get_dir(&connector, "/guest/dir", dst.to_str().unwrap(), &opts);
    srv.join().unwrap();
    assert_eq!(res.error, Some(ExecError::Cancelled), "{res:?}");
    let msg = res.message.as_deref().unwrap_or("");
    assert!(!msg.contains("Nothing was started"), "{msg}");
    assert!(!dst.exists(), "partial destination must not be published");
}

/// `--wait` retries recursive directory copy when the guest is temporarily `busy`.
#[test]
fn recursive_cp_wait_retries_on_busy() {
    struct BusyThenOkConnector {
        tries: std::sync::atomic::AtomicUsize,
        peers: std::cell::RefCell<Vec<std::thread::JoinHandle<()>>>,
    }
    impl GuestConnector for BusyThenOkConnector {
        fn connect(&self) -> Result<Box<dyn GuestStream>, ConnectError> {
            let attempt = self.tries.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            let (ours, theirs) = std::os::unix::net::UnixStream::pair()?;
            self.peers.borrow_mut().push(std::thread::spawn(move || {
                let mut peer = MockV2End::new(theirs);
                peer.answer_hello(&["exec", "cp", FEATURE_CP_DIR]);
                let _ = peer.read_open();
                if attempt == 0 {
                    let busy = encode_cp_result_v2(&CpResultPayload {
                        error: Some(ExecError::Busy),
                        ..Default::default()
                    })
                    .unwrap();
                    peer.send(FrameType::Result, CLIENT_STREAM_ID, &busy);
                    return;
                }
                let mut writer = PaxWriter::new(Vec::new(), PaxLimits::default());
                writer.begin_file("after-busy.txt", 4, 0o644).unwrap();
                writer.write_file_chunk(b"good").unwrap();
                writer.end_file().unwrap();
                let (tar, _) = writer.finish().unwrap();
                peer.send(FrameType::Data, CLIENT_STREAM_ID, &tar);
                peer.send(FrameType::Data, CLIENT_STREAM_ID, &[]);
                let ok = encode_cp_result_v2(&CpResultPayload { files: 1, bytes: 4, ..Default::default() })
                    .unwrap();
                peer.send(FrameType::Result, CLIENT_STREAM_ID, &ok);
            }));
            Ok(Box::new(ours))
        }
        fn wire_mode(&self) -> WireMode {
            WireMode::V2Broker
        }
        fn may_come(&self, error: ExecError) -> bool {
            crate::guest_exec::connect::is_worth_the_wait(error)
        }
    }

    let scratch = Scratch::new();
    let dst = scratch.path("busy-dir");
    let connector = BusyThenOkConnector {
        tries: std::sync::atomic::AtomicUsize::new(0),
        peers: std::cell::RefCell::new(Vec::new()),
    };
    let mut opts = quick_options();
    opts.wait = Some(std::time::Duration::from_secs(5));
    let res = run_cp_get_dir(&connector, "/guest/busy", dst.to_str().unwrap(), &opts);
    for peer in connector.peers.into_inner() {
        peer.join().unwrap();
    }
    assert_eq!((res.error, res.files, res.bytes), (None, 1, 4), "{res:?}");
    assert_eq!(fs::read(dst.join("after-busy.txt")).unwrap(), b"good");
    assert_eq!(connector.tries.load(std::sync::atomic::Ordering::Acquire), 2);
}

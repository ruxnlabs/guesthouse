// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reusable local Unix-socket v2 broker mock for unit and CLI tests.

use guesthouse_guest_exec::frame::CONNECTION_STREAM;
use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, HelloV2, OpenRequestV2, V2FrameDecoder,
    encode_cp_result_v2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpOpen, CpPutOpen, CpResultPayload, CreditPayload, ExecError, ExecOpen, ExecResultPayload, FrameType,
    MAX_PAYLOAD_LEN, OpenKind, encode_frame,
};
use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone)]
pub(crate) enum MockExecReply {
    Script {
        stdout: Vec<u8>,
        stderr: Vec<u8>,
        exit_code: Option<i64>,
        error: Option<ExecError>,
        message: Option<String>,
        duration_ms: u64,
        delay: Duration,
    },
    /// Streams stdout chunks and waits for CANCEL (or times out).
    WaitForCancel { chunk: Vec<u8>, max_wait: Duration },
    /// Reads stdin DATA chunks until 0-byte EOF, granting CREDIT and echoing to stdout.
    EchoStdin { exit_code: i64, stderr: Vec<u8> },
    /// Exits early after reading at most `stop_after` stdin bytes without waiting for stdin EOF.
    EarlyExit { stop_after: usize, stdout: Vec<u8>, exit_code: i64 },
}

type UploadLog = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[derive(Clone)]
pub(crate) struct MockBroker {
    handler: Arc<dyn Fn(OpenKind) -> MockOutcome + Send + Sync>,
    recorded: Arc<Mutex<Vec<OpenKind>>>,
    recorded_v2: Arc<Mutex<Vec<OpenRequestV2>>>,
    received_uploads: UploadLog,
    hello: HelloV2,
}

#[derive(Clone)]
pub(crate) enum MockOutcome {
    Exec(MockExecReply),
    CpGet {
        bytes: Vec<u8>,
        error: Option<ExecError>,
        message: Option<String>,
        delay: Duration,
    },
    CpPut {
        error: Option<ExecError>,
        message: Option<String>,
        report_bytes: Option<u64>,
    },
    CpDirGet {
        bytes: Vec<u8>,
        files: u64,
        reported_bytes: u64,
        error: Option<ExecError>,
        message: Option<String>,
        skipped: Vec<String>,
    },
    CpDirPut {
        files: u64,
        reported_bytes: Option<u64>,
        error: Option<ExecError>,
        message: Option<String>,
        skipped: Vec<String>,
    },
}

pub(crate) struct RunningBroker {
    pub(crate) recorded: Arc<Mutex<Vec<OpenKind>>>,
    pub(crate) recorded_v2: Arc<Mutex<Vec<OpenRequestV2>>>,
    pub(crate) received_uploads: UploadLog,
    thread: Option<JoinHandle<()>>,
}

impl RunningBroker {
    pub(crate) fn join(mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl MockBroker {
    pub(crate) fn start(
        socket: &Path,
        accept_count: usize,
        handler: impl Fn(OpenKind) -> MockOutcome + Send + Sync + 'static,
    ) -> RunningBroker {
        Self::start_with_hello(
            socket,
            accept_count,
            HelloV2::new(DEFAULT_MAX_STREAMS, DEFAULT_INITIAL_WINDOW),
            handler,
        )
    }

    pub(crate) fn start_with_hello(
        socket: &Path,
        accept_count: usize,
        hello: HelloV2,
        handler: impl Fn(OpenKind) -> MockOutcome + Send + Sync + 'static,
    ) -> RunningBroker {
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).expect("bind mock agent-v2.sock");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let recorded_v2 = Arc::new(Mutex::new(Vec::new()));
        let received_uploads = Arc::new(Mutex::new(Vec::new()));
        let broker = Self {
            handler: Arc::new(handler),
            recorded: recorded.clone(),
            recorded_v2: recorded_v2.clone(),
            received_uploads: received_uploads.clone(),
            hello,
        };
        let thread = thread::spawn(move || {
            for stream in listener.incoming().take(accept_count) {
                let Ok(stream) = stream else { break };
                broker.serve_one(stream);
            }
        });
        RunningBroker { recorded, recorded_v2, received_uploads, thread: Some(thread) }
    }

    fn serve_one(&self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut decoder = V2FrameDecoder::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        let mut pending = Vec::new();
        let mut saw_hello = false;
        let open_frame = loop {
            if !pending.is_empty() {
                let mut slice = pending.as_slice();
                let res = decoder.next_frame(&mut slice);
                let consumed = pending.len() - slice.len();
                pending.drain(..consumed);
                if let Ok(Some(frame)) = res {
                    if frame.kind == FrameType::Hello && frame.stream_id == CONNECTION_STREAM && !saw_hello {
                        saw_hello = true;
                        let reply = self.hello.encode().unwrap();
                        let raw = encode_frame(FrameType::Hello, CONNECTION_STREAM, &reply).unwrap();
                        if stream.write_all(&raw).is_err() || stream.flush().is_err() {
                            return;
                        }
                        continue;
                    }
                    break frame;
                }
            }
            let n = match stream.read(&mut buf) {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            pending.extend_from_slice(&buf[..n]);
        };
        if open_frame.kind != FrameType::Open || open_frame.stream_id != CLIENT_STREAM_ID {
            return;
        }
        let Ok(open_v2) = serde_json::from_slice::<OpenRequestV2>(&open_frame.payload) else {
            return;
        };
        let open = open_request_to_kind(&open_v2);
        self.recorded_v2.lock().unwrap().push(open_v2);
        self.recorded.lock().unwrap().push(open.clone());
        match (self.handler)(open.clone()) {
            MockOutcome::Exec(MockExecReply::Script {
                stdout,
                stderr,
                exit_code,
                error,
                message,
                duration_ms,
                delay,
            }) => {
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                for chunk in stdout.chunks(MAX_PAYLOAD_LEN) {
                    let _ = send_frame(&mut stream, FrameType::Stdout, chunk);
                }
                for chunk in stderr.chunks(MAX_PAYLOAD_LEN) {
                    let _ = send_frame(&mut stream, FrameType::Stderr, chunk);
                }
                let payload = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: exit_code.filter(|_| error.is_none()),
                    error,
                    message,
                    duration_ms,
                    killed_children: false,
                    lens: None,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::Exec(MockExecReply::WaitForCancel { chunk, max_wait }) => {
                if !chunk.is_empty() {
                    let _ = send_frame(&mut stream, FrameType::Stdout, &chunk);
                }
                let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
                let start = std::time::Instant::now();
                let mut cancelled = false;
                while start.elapsed() < max_wait {
                    if !pending.is_empty() {
                        let mut slice = pending.as_slice();
                        while let Ok(Some(f)) = decoder.next_frame(&mut slice) {
                            if f.kind == FrameType::Cancel {
                                cancelled = true;
                            }
                        }
                        let consumed = pending.len() - slice.len();
                        pending.drain(..consumed);
                        if cancelled {
                            break;
                        }
                    }
                    match stream.read(&mut buf) {
                        Ok(0) => {
                            cancelled = true;
                            break;
                        }
                        Ok(n) => {
                            pending.extend_from_slice(&buf[..n]);
                        }
                        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                        }
                        Err(_) => {
                            cancelled = true;
                            break;
                        }
                    }
                }
                let payload = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: None,
                    error: Some(if cancelled { ExecError::Cancelled } else { ExecError::Timeout }),
                    message: Some(if cancelled { "cancelled".into() } else { "timed out".into() }),
                    duration_ms: u64::try_from(start.elapsed().as_millis()).unwrap_or(0),
                    killed_children: cancelled,
                    lens: None,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::Exec(MockExecReply::EchoStdin { exit_code, stderr }) => {
                let mut saw_eof = false;
                while !saw_eof {
                    if !pending.is_empty() {
                        let mut slice = pending.as_slice();
                        loop {
                            match decoder.next_frame(&mut slice) {
                                Ok(Some(f)) if f.kind == FrameType::Data => {
                                    if f.payload.is_empty() {
                                        saw_eof = true;
                                        break;
                                    }
                                    let len = f.payload.len() as u32;
                                    let _ = send_frame(&mut stream, FrameType::Stdout, &f.payload);
                                    let _ = send_frame(
                                        &mut stream,
                                        FrameType::Credit,
                                        &CreditPayload(len).encode(),
                                    );
                                }
                                Ok(Some(f)) if f.kind == FrameType::Cancel => {
                                    let payload = encode_exec_result_v2(&ExecResultPayload {
                                        exit_code: None,
                                        error: Some(ExecError::Cancelled),
                                        message: Some("cancelled".into()),
                                        duration_ms: 1,
                                        killed_children: true,
                                        lens: None,
                                    })
                                    .unwrap();
                                    let _ = send_frame(&mut stream, FrameType::Result, &payload);
                                    return;
                                }
                                Ok(None) => break,
                                _ => return,
                            }
                        }
                        let consumed = pending.len() - slice.len();
                        pending.drain(..consumed);
                        if saw_eof {
                            break;
                        }
                    }
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&buf[..n]);
                }
                if !stderr.is_empty() {
                    let _ = send_frame(&mut stream, FrameType::Stderr, &stderr);
                }
                let payload = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: Some(exit_code),
                    error: None,
                    message: None,
                    duration_ms: 1,
                    killed_children: false,
                    lens: None,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::Exec(MockExecReply::EarlyExit { stop_after, stdout, exit_code }) => {
                let mut seen = 0usize;
                while seen < stop_after {
                    if !pending.is_empty() {
                        let mut slice = pending.as_slice();
                        while let Ok(Some(f)) = decoder.next_frame(&mut slice) {
                            if f.kind == FrameType::Data {
                                seen += f.payload.len();
                                if f.payload.is_empty() {
                                    seen = stop_after;
                                    break;
                                }
                            }
                        }
                        let consumed = pending.len() - slice.len();
                        pending.drain(..consumed);
                        if seen >= stop_after {
                            break;
                        }
                    }
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&buf[..n]);
                }
                if !stdout.is_empty() {
                    let _ = send_frame(&mut stream, FrameType::Stdout, &stdout);
                }
                let payload = encode_exec_result_v2(&ExecResultPayload {
                    exit_code: Some(exit_code),
                    error: None,
                    message: None,
                    duration_ms: 1,
                    killed_children: false,
                    lens: None,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::CpDirGet { bytes, files, reported_bytes, error, message, skipped } => {
                if error.is_none() {
                    for chunk in bytes.chunks(MAX_PAYLOAD_LEN) {
                        let _ = send_frame(&mut stream, FrameType::Data, chunk);
                    }
                    let _ = send_frame(&mut stream, FrameType::Data, &[]);
                }
                let payload = encode_cp_result_v2(&CpResultPayload {
                    error,
                    failure_kind: None,
                    message,
                    files: if error.is_none() { files } else { 0 },
                    bytes: if error.is_none() { reported_bytes } else { 0 },
                    skipped,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::CpDirPut { files, reported_bytes, error, message, skipped } => {
                let remote_path = match &open {
                    OpenKind::CpPut(put) => put.path.clone(),
                    _ => String::new(),
                };
                let mut uploaded = Vec::new();
                let mut saw_eof = false;
                while !saw_eof {
                    if !pending.is_empty() {
                        let mut slice = pending.as_slice();
                        loop {
                            match decoder.next_frame(&mut slice) {
                                Ok(Some(f)) if f.kind == FrameType::Data => {
                                    if f.payload.is_empty() {
                                        saw_eof = true;
                                        break;
                                    }
                                    let len = f.payload.len() as u32;
                                    uploaded.extend_from_slice(&f.payload);
                                    let _ = send_frame(
                                        &mut stream,
                                        FrameType::Credit,
                                        &CreditPayload(len).encode(),
                                    );
                                }
                                Ok(Some(f)) if f.kind == FrameType::Cancel => {
                                    let payload = encode_cp_result_v2(&CpResultPayload {
                                        error: Some(ExecError::Cancelled),
                                        failure_kind: None,
                                        message: Some("upload cancelled".into()),
                                        files: 0,
                                        bytes: 0,
                                        skipped: vec![],
                                    })
                                    .unwrap();
                                    let _ = send_frame(&mut stream, FrameType::Result, &payload);
                                    return;
                                }
                                Ok(None) => break,
                                _ => return,
                            }
                        }
                        let consumed = pending.len() - slice.len();
                        pending.drain(..consumed);
                        if saw_eof {
                            break;
                        }
                    }
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&buf[..n]);
                }
                let total = reported_bytes.unwrap_or(uploaded.len() as u64);
                self.received_uploads.lock().unwrap().push((remote_path, uploaded));
                let payload = encode_cp_result_v2(&CpResultPayload {
                    error,
                    failure_kind: None,
                    message,
                    files: if error.is_none() { files } else { 0 },
                    bytes: if error.is_none() { total } else { 0 },
                    skipped,
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::CpGet { bytes, error, message, delay } => {
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                if error.is_none() {
                    for chunk in bytes.chunks(MAX_PAYLOAD_LEN) {
                        let _ = send_frame(&mut stream, FrameType::Data, chunk);
                    }
                    let _ = send_frame(&mut stream, FrameType::Data, &[]);
                }
                let payload = encode_cp_result_v2(&CpResultPayload {
                    error,
                    failure_kind: None,
                    message,
                    files: u64::from(error.is_none()),
                    bytes: if error.is_none() { bytes.len() as u64 } else { 0 },
                    skipped: vec![],
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
            MockOutcome::CpPut { error, message, report_bytes } => {
                let remote_path = match &open {
                    OpenKind::CpPut(put) => put.path.clone(),
                    _ => String::new(),
                };
                let mut uploaded = Vec::new();
                let mut saw_eof = false;
                while !saw_eof {
                    if !pending.is_empty() {
                        let mut slice = pending.as_slice();
                        loop {
                            match decoder.next_frame(&mut slice) {
                                Ok(Some(f)) if f.kind == FrameType::Data => {
                                    if f.payload.is_empty() {
                                        saw_eof = true;
                                        break;
                                    }
                                    uploaded.extend_from_slice(&f.payload);
                                }
                                Ok(Some(f)) if f.kind == FrameType::Cancel => {
                                    let payload = encode_cp_result_v2(&CpResultPayload {
                                        error: Some(ExecError::Cancelled),
                                        failure_kind: None,
                                        message: Some("upload cancelled".into()),
                                        files: 0,
                                        bytes: 0,
                                        skipped: vec![],
                                    })
                                    .unwrap();
                                    let _ = send_frame(&mut stream, FrameType::Result, &payload);
                                    return;
                                }
                                Ok(None) => break,
                                _ => return,
                            }
                        }
                        let consumed = pending.len() - slice.len();
                        pending.drain(..consumed);
                        if saw_eof {
                            break;
                        }
                    }
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    pending.extend_from_slice(&buf[..n]);
                }
                let total = report_bytes.unwrap_or(uploaded.len() as u64);
                self.received_uploads.lock().unwrap().push((remote_path, uploaded));
                let payload = encode_cp_result_v2(&CpResultPayload {
                    error,
                    failure_kind: None,
                    message,
                    files: u64::from(error.is_none()),
                    bytes: if error.is_none() { total } else { 0 },
                    skipped: vec![],
                })
                .unwrap();
                let _ = send_frame(&mut stream, FrameType::Result, &payload);
            }
        }
    }
}

fn send_frame(stream: &mut UnixStream, kind: FrameType, payload: &[u8]) -> io::Result<()> {
    let bytes = encode_frame(kind, CLIENT_STREAM_ID, payload).map_err(io::Error::other)?;
    stream.write_all(&bytes)?;
    stream.flush()
}

fn open_request_to_kind(request: &OpenRequestV2) -> OpenKind {
    match request {
        OpenRequestV2::Exec { argv, cwd, env, admin, unprivileged, desktop, stdin, timeout_ms, lens } => {
            let mut iter = argv.iter().cloned();
            let command = iter.next().unwrap_or_default();
            OpenKind::Exec(ExecOpen {
                command,
                args: iter.collect(),
                cwd: cwd.clone(),
                env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                admin: *admin,
                unprivileged: *unprivileged,
                desktop: *desktop,
                stdin: *stdin,
                timeout_ms: *timeout_ms,
                lens: lens.clone(),
            })
        }
        OpenRequestV2::CpIn { path, mode, size, recursive } => OpenKind::CpPut(CpPutOpen {
            path: path.clone(),
            size_hint: *size,
            mode: *mode,
            recursive: *recursive,
        }),
        OpenRequestV2::CpOut { path, recursive } => {
            OpenKind::CpGet(CpOpen { path: path.clone(), recursive: *recursive })
        }
    }
}

pub(crate) fn dummy_exec(command: &str) -> ExecOpen {
    ExecOpen {
        command: command.into(),
        args: vec![],
        cwd: None,
        env: vec![],
        admin: false,
        unprivileged: false,
        desktop: false,
        stdin: false,
        timeout_ms: Some(5_000),
        lens: None,
    }
}

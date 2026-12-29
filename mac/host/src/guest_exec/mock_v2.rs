// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! Reusable local Unix-socket v2 broker mock for unit and CLI tests.

use guesthouse_guest_exec::v2::{
    CLIENT_STREAM_ID, V2FrameDecoder, decode_open_v2, encode_cp_result_v2, encode_exec_result_v2,
};
use guesthouse_guest_exec::{
    CpResultPayload, ExecError, ExecOpen, ExecResultPayload, FrameType, MAX_PAYLOAD_LEN, OpenKind,
    encode_frame,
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
}

type UploadLog = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

#[derive(Clone)]
pub(crate) struct MockBroker {
    handler: Arc<dyn Fn(OpenKind) -> MockOutcome + Send + Sync>,
    recorded: Arc<Mutex<Vec<OpenKind>>>,
    received_uploads: UploadLog,
}

#[derive(Clone)]
pub(crate) enum MockOutcome {
    Exec(MockExecReply),
    CpGet { bytes: Vec<u8>, error: Option<ExecError>, message: Option<String>, delay: Duration },
    CpPut { error: Option<ExecError>, message: Option<String>, report_bytes: Option<u64> },
}

pub(crate) struct RunningBroker {
    pub(crate) recorded: Arc<Mutex<Vec<OpenKind>>>,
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
        let _ = std::fs::remove_file(socket);
        let listener = UnixListener::bind(socket).expect("bind mock agent-v2.sock");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let received_uploads = Arc::new(Mutex::new(Vec::new()));
        let broker = Self {
            handler: Arc::new(handler),
            recorded: recorded.clone(),
            received_uploads: received_uploads.clone(),
        };
        let thread = thread::spawn(move || {
            for stream in listener.incoming().take(accept_count) {
                let Ok(stream) = stream else { break };
                broker.serve_one(stream);
            }
        });
        RunningBroker { recorded, received_uploads, thread: Some(thread) }
    }

    fn serve_one(&self, mut stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let mut decoder = V2FrameDecoder::new();
        let mut buf = vec![0u8; MAX_PAYLOAD_LEN];
        let mut pending = Vec::new();
        let open_frame = loop {
            if !pending.is_empty() {
                let mut slice = pending.as_slice();
                let res = decoder.next_frame(&mut slice);
                let consumed = pending.len() - slice.len();
                pending.drain(..consumed);
                if let Ok(Some(frame)) = res {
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
        let Ok(open) = decode_open_v2(&open_frame.payload) else {
            return;
        };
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
    }
}

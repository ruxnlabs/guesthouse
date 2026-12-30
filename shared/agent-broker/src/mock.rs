use guesthouse_agent_proto::{
    CpResult, DEFAULT_INITIAL_WINDOW, DEFAULT_MAX_STREAMS, ExecResult, Frame, FrameType, Hello, MAX_PAYLOAD,
    OpenRequest, PROTOCOL_VERSION, STREAM_CONTROL, WireError, read_frame, write_frame,
};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

struct StreamState {
    window: u32,
    cancelled: bool,
    cp_bytes: u64,
    cp_in: bool,
}

struct GuestShared {
    streams: Mutex<HashMap<u32, StreamState>>,
    wake: Condvar,
    out: Mutex<Box<dyn Write + Send>>,
    cancelled: Mutex<HashSet<u32>>,
}

impl GuestShared {
    fn send(&self, frame: &Frame) -> Result<(), WireError> {
        let mut guard = self.out.lock().unwrap_or_else(|e| e.into_inner());
        write_frame(&mut *guard, frame)
    }

    fn send_with_credit(&self, frame: &Frame) -> Result<bool, WireError> {
        let cost = frame.consumes_window().unwrap_or(0);
        if cost > 0 {
            let mut st = self.streams.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                let Some(entry) = st.get_mut(&frame.stream_id) else { return Ok(false) };
                if entry.cancelled {
                    return Ok(false);
                }
                if entry.window >= cost {
                    entry.window -= cost;
                    break;
                }
                st = self.wake.wait(st).unwrap_or_else(|e| e.into_inner());
            }
        }
        self.send(frame)?;
        Ok(true)
    }

    fn is_cancelled(&self, sid: u32) -> bool {
        self.cancelled.lock().unwrap_or_else(|e| e.into_inner()).contains(&sid)
    }
}

/// Runs a mock guest implementing `agent.sock` v2 over the provided reader/writer pair.
pub fn run_mock_guest(
    mut reader: Box<dyn Read + Send>,
    mut writer: Box<dyn Write + Send>,
) -> Result<(), WireError> {
    let host_frame = read_frame(&mut reader)?;
    if host_frame.frame_type != FrameType::Hello || host_frame.stream_id != STREAM_CONTROL {
        return Err(WireError::UnknownType(host_frame.frame_type as u8));
    }
    let host_hello: Hello = host_frame.decode_json()?;
    let initial_window = host_hello.initial_window.min(DEFAULT_INITIAL_WINDOW);
    let max_streams = host_hello.max_streams.min(DEFAULT_MAX_STREAMS);
    let reply = Hello {
        version: PROTOCOL_VERSION,
        features: vec!["exec".into(), "cp_in".into(), "cp_out".into()],
        max_streams,
        initial_window,
        session: host_hello.session,
    };
    write_frame(&mut writer, &Frame::json(FrameType::Hello, STREAM_CONTROL, &reply)?)?;

    let shared = Arc::new(GuestShared {
        streams: Mutex::new(HashMap::new()),
        wake: Condvar::new(),
        out: Mutex::new(writer),
        cancelled: Mutex::new(HashSet::new()),
    });

    loop {
        let frame = match read_frame(&mut reader) {
            Ok(f) => f,
            Err(WireError::Eof) => return Ok(()),
            Err(e) => return Err(e),
        };
        let sid = frame.stream_id;
        match frame.frame_type {
            FrameType::Open => {
                let req: OpenRequest = frame.decode_json()?;
                let cp_in = matches!(req, OpenRequest::CpIn { .. });
                shared.streams.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    sid,
                    StreamState { window: initial_window, cancelled: false, cp_bytes: 0, cp_in },
                );
                if !cp_in {
                    let s = Arc::clone(&shared);
                    thread::spawn(move || handle_mock_request(s, sid, req));
                }
            }
            FrameType::Data if frame.is_eof() => {
                let cp_bytes = shared.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
                if let Some(entry) = cp_bytes {
                    let res = CpResult { bytes: entry.cp_bytes, error: None };
                    let _ = shared.send(&Frame::json(FrameType::Result, sid, &res)?);
                }
            }
            FrameType::Data => {
                let len = frame.payload.len() as u32;
                let accepted = {
                    let mut st = shared.streams.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = st.get_mut(&sid)
                        && entry.cp_in
                        && !entry.cancelled
                    {
                        entry.cp_bytes += u64::from(len);
                        true
                    } else {
                        false
                    }
                };
                if accepted {
                    let _ = shared.send(&Frame::credit(sid, len));
                }
            }
            FrameType::Credit => {
                let bytes = frame.credit_bytes()?;
                if let Some(entry) = shared.streams.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&sid) {
                    entry.window = entry.window.saturating_add(bytes);
                }
                shared.wake.notify_all();
            }
            FrameType::Cancel => {
                shared.cancelled.lock().unwrap_or_else(|e| e.into_inner()).insert(sid);
                if let Some(entry) = shared.streams.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&sid) {
                    entry.cancelled = true;
                }
                shared.wake.notify_all();
            }
            _ => {}
        }
    }
}

fn handle_mock_request(shared: Arc<GuestShared>, sid: u32, req: OpenRequest) {
    match req {
        OpenRequest::Exec { argv, .. } => {
            let line = format!("mock exec: {}\n", argv.join(" "));
            let _ = shared.send_with_credit(&Frame::new(FrameType::Stdout, sid, line.into_bytes()));
            let res = ExecResult { exit_code: Some(0), duration_ms: 1, ..ExecResult::default() };
            if let Ok(frame) = Frame::json(FrameType::Result, sid, &res) {
                let _ = shared.send(&frame);
            }
        }
        OpenRequest::CpOut { path, .. } => {
            let mut remaining =
                path.strip_prefix("size:").and_then(|raw| raw.parse::<usize>().ok()).unwrap_or(1024);
            let total = remaining as u64;
            while remaining > 0 && !shared.is_cancelled(sid) {
                let chunk_len = remaining.min(MAX_PAYLOAD);
                let frame = Frame::new(FrameType::Data, sid, vec![b'X'; chunk_len]);
                match shared.send_with_credit(&frame) {
                    Ok(true) => remaining -= chunk_len,
                    _ => break,
                }
            }
            if !shared.is_cancelled(sid) {
                let _ = shared.send(&Frame::data_eof(sid));
            }
            let res = CpResult { bytes: total, error: None };
            if let Ok(frame) = Frame::json(FrameType::Result, sid, &res) {
                let _ = shared.send(&frame);
            }
        }
        OpenRequest::CpIn { .. } => {}
    }
    shared.streams.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
    shared.cancelled.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
}

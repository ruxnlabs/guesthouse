//! A viewer's connection to the screen helper in a Windows guest on Guesthouse's own VMM.
//!
//! For MCP clients, texts and mode requests flow through two anonymous pipes and the service reports
//! helper state back via [`HelperSays`]. For interactive Windows viewer windows, an optional duplex
//! named pipe speaks `guesthouse_clipboard_core`'s line protocol so copied text flows both ways.
//! Neither the viewer nor any other program can call the guest directly, and non-clipboard bytes
//! from the guest close the connection without ever reaching the viewer.

use std::io::{self, BufReader, PipeReader, PipeWriter, Read, Write};
use std::os::windows::io::{AsHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use guesthouse_clipboard_core::wire::TOOK;
use guesthouse_clipboard_core::{passes, read_line, text_line};
use guesthouse_frames_core::wire::{Packet, Reassembly};
use guesthouse_hcs::handles::{Rights, give};
use guesthouse_hcs::hvsock::handoff::HelperSays;
use guesthouse_hcs::serial::SerialPort;
use guesthouse_host_windows::ssh::{Dial, GuestSocket};
use serde_json::{Value, json};
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::CreateEventW;

/// The pause between two connections. The helper may be there only long after the viewer, once Windows is up.
const BETWEEN_CALLS: Duration = Duration::from_secs(1);
/// Longest JSON control line parsed for clipboard `id` extraction.
const CLIPBOARD_HELLO: &[u8] = b"{\"hello\":1,\"kinds\":[\"text\",\"took\"]}\n";
static PIPE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct State {
    /// The viewer has gone.
    over: bool,
    /// The connection, once a text would get to the helper.
    call: Option<Box<dyn GuestSocket>>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    clipboard_out: Mutex<Option<Arc<SerialPort>>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the viewer is still there after that long.
    fn waits(&self, pause: Duration) -> bool {
        let waited = self.changed.wait_timeout_while(self.lock(), pause, |state| !state.over);
        !waited.unwrap_or_else(PoisonError::into_inner).0.over
    }

    fn send_clipboard(&self, line: &[u8]) {
        let port = self.clipboard_out.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(port) = port {
            let _ = port.write_all(line);
        }
    }

    fn close_clipboard(&self) {
        self.clipboard_out.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// Calls `helper` for as long as the viewer with the ID `process` keeps its ends of the two pipes, whose numbers
/// there this gives, as [`guesthouse_hcs::hvsock::handoff::OwnVmm::Open`] has them.
#[cfg(test)]
pub(super) fn start(helper: impl Dial, process: u32) -> io::Result<[u64; 2]> {
    start_with_clipboard(helper, process, false).map(|(pipes, _)| pipes)
}

/// Starts helper bridging and optionally opens a two-way clipboard pipe handed to `process`.
pub(super) fn start_with_clipboard(
    helper: impl Dial,
    process: u32,
    with_clipboard: bool,
) -> io::Result<([u64; 2], Option<u64>)> {
    let (says, tells) = io::pipe()?;
    let (texts, writes) = io::pipe()?;
    let given =
        [give(says.as_handle(), process, Rights::Same)?, give(writes.as_handle(), process, Rights::Same)?];
    let (clip_server, clip_given) = if with_clipboard {
        let (server, client) = clipboard_pipe()?;
        let handle = give(client.as_handle(), process, Rights::Same)?;
        drop(client);
        (Some(Arc::new(server)), Some(handle))
    } else {
        (None, None)
    };
    let clip_reader = clip_server.clone();
    let shared = Arc::new(Shared { clipboard_out: Mutex::new(clip_server), ..Shared::default() });
    let its = Arc::clone(&shared);
    let answers = tells.try_clone()?;
    thread::Builder::new().name("helper caller".into()).spawn(move || call(&helper, &tells, &its))?;
    if let Some(clip_reader) = clip_reader {
        let clip_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("helper clipboard".into())
            .spawn(move || pass_clipboard(clip_reader, &clip_shared))?;
    }
    thread::Builder::new().name("helper texts".into()).spawn(move || {
        // It ends with the viewer, or with one that says something else than texts.
        let _ = pass_on(&texts, &answers, &shared);
        let call = {
            let mut state = shared.lock();
            state.over = true;
            state.call.take()
        };
        shared.close_clipboard();
        shared.changed.notify_all();
        call.inspect(|call| call.close());
    })?;
    Ok((given, clip_given))
}

/// Creates a single-instance duplex overlapped named pipe pair whose ends both allow concurrent
/// read and write via `guesthouse_hcs::serial::SerialPort`.
fn clipboard_pipe() -> io::Result<(SerialPort, OwnedHandle)> {
    let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!(r"\\.\pipe\gh-win-clip-{}-{seq}", std::process::id());
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // SAFETY: creates a local single-instance overlapped pipe and connects an in-process client handle.
    unsafe {
        let server_raw = CreateNamedPipeW(
            wide.as_ptr(),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            1,
            64 * 1024,
            64 * 1024,
            0,
            std::ptr::null(),
        );
        if server_raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let server_owned = OwnedHandle::from_raw_handle(server_raw.cast());
        let event_raw = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
        if event_raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let _event = OwnedHandle::from_raw_handle(event_raw.cast());
        let mut overlapped: OVERLAPPED = std::mem::zeroed();
        overlapped.hEvent = event_raw;
        let client_raw = CreateFileW(
            wide.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        );
        if client_raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let client = OwnedHandle::from_raw_handle(client_raw.cast());
        if ConnectNamedPipe(server_raw, &mut overlapped) == 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error().map(|c| c as u32) {
                Some(ERROR_PIPE_CONNECTED) => {}
                Some(ERROR_IO_PENDING) => {
                    let mut transferred = 0u32;
                    if GetOverlappedResult(server_raw, &overlapped, &mut transferred, 1) == 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                _ => return Err(err),
            }
        }
        Ok((SerialPort::from_opened(server_owned), client))
    }
}

fn say(mut to: &PipeWriter, said: HelperSays) -> bool {
    to.write_all(&[said as u8]).is_ok()
}

/// One connection to the helper after another.
fn call(helper: &impl Dial, tells: &PipeWriter, shared: &Shared) {
    loop {
        if let Ok(mut call) = helper.dial() {
            let goes_on = has(call.as_mut(), tells, shared);
            call.close();
            if !goes_on {
                return;
            }
        }
        if !shared.waits(BETWEEN_CALLS) {
            return;
        }
    }
}

/// Lets texts go to `call` until it ends, and forwards valid clipboard packets from the guest to
/// the viewer's clipboard pipe. Returns whether the viewer is still there.
fn has(call: &mut dyn GuestSocket, tells: &PipeWriter, shared: &Shared) -> bool {
    let Ok(other) = call.try_clone() else { return true };
    {
        let mut state = shared.lock();
        if state.over {
            return false;
        }
        state.call = Some(other);
    }
    let is_told = say(tells, HelperSays::There);
    if is_told {
        shared.send_clipboard(CLIPBOARD_HELLO);
        let mut incoming = Reassembly::default();
        let mut bytes = vec![0u8; 64 * 1024];
        'read: loop {
            let read = match call.read(&mut bytes) {
                Ok(0) | Err(_) => break,
                Ok(read) => read,
            };
            incoming.feed(&bytes[..read]);
            loop {
                match incoming.take() {
                    Ok(Some(Packet::Clipboard(text))) if passes(&text) && !text.contains('\0') => {
                        shared.send_clipboard(text_line(&text).as_bytes());
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    // Anything malformed closes the connection without sending anything to the viewer.
                    Err(_) => break 'read,
                }
            }
        }
    }
    shared.lock().call = None;
    is_told && say(tells, HelperSays::Gone)
}

/// Extracts clipboard text and optional request id from a viewer JSON line.
fn parse_clipboard_text(line: &str) -> Option<(String, Option<u64>)> {
    let value: Value = serde_json::from_str(line).ok()?;
    let text = value.get("text")?.as_str()?.to_owned();
    let id = value.get("id").and_then(Value::as_u64);
    Some((text, id))
}

struct ClipInput<'a>(&'a SerialPort);

impl Read for ClipInput<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.read(bytes)
    }
}

/// Reads JSON clipboard lines from the viewer's clipboard pipe and forwards them to the helper.
fn pass_clipboard(clip_reader: Arc<SerialPort>, shared: &Shared) {
    let mut reader = BufReader::new(ClipInput(&clip_reader));
    while let Ok(Some(line)) = read_line(&mut reader) {
        let Some((text, id)) = parse_clipboard_text(&line) else { continue };
        if !passes(&text) || text.contains('\0') {
            if let Some(id) = id {
                let refuse = format!("{}\n", json!({ "refuse": { "id": id, "why": "invalid text" } }));
                shared.send_clipboard(refuse.as_bytes());
            }
            continue;
        }
        let call = shared.lock().call.as_ref().and_then(|call| call.try_clone().ok());
        let is_passed =
            call.is_some_and(|mut call| call.write_all(&Packet::Clipboard(text).encode()).is_ok());
        if let Some(id) = id {
            let reply = if is_passed {
                format!("{}\n", json!({ TOOK: id }))
            } else {
                format!("{}\n", json!({ "refuse": { "id": id, "why": "helper unavailable" } }))
            };
            shared.send_clipboard(reply.as_bytes());
        }
    }
}

/// Passes on the viewer's texts and nothing else, and answers each.
fn pass_on(mut texts: &PipeReader, answers: &PipeWriter, shared: &Shared) -> io::Result<()> {
    let (mut incoming, mut bytes) = (Reassembly::default(), vec![0; 64 << 10]);
    loop {
        let read = texts.read(&mut bytes)?;
        if read == 0 {
            return Ok(());
        }
        incoming.feed(&bytes[..read]);
        while let Some(packet) = incoming.take().map_err(|error| io::Error::other(error.to_string()))? {
            if !matches!(packet, Packet::Clipboard(_) | Packet::Mode(_)) {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // Not with the lock held, as the guest may take its time.
            let call = shared.lock().call.as_ref().and_then(|call| call.try_clone().ok());
            let is_passed = call.is_some_and(|mut call| call.write_all(&packet.encode()).is_ok());
            if !say(answers, if is_passed { HelperSays::Passed } else { HelperSays::NotPassed }) {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests;

//! The serial port that the host's broker has the other end of, and the thread that serves it.
//!
//! Its driver needs a read and a write under way at once, so each is an overlapped call with an event of its
//! own. No call is left behind: before its buffer and its event go, Windows has said that it is over, also
//! if it was cancelled.

use super::listen::{MOST_WRITTEN, Port, STOP_WITHIN, Served, listen};
use super::{Transport, run_command};
use crate::broker::windows::sys::{Event, milliseconds};
use guesthouse_guest_exec::v2::{AGENT_V2_PORT_NAME, DEFAULT_MAX_STREAMS};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Instant;
use windows_sys::Win32::Foundation::{
    ERROR_IO_PENDING, ERROR_OPERATION_ABORTED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, ReadFile, WriteFile};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::WaitForMultipleObjects;

/// The port, open for one connection.
struct SerialPort {
    file: Arc<File>,
    /// Set for good when the connection is over.
    over: Event,
    /// The agent ends.
    stop: Arc<AtomicBool>,
}

enum Buffer<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

impl SerialPort {
    /// Nobody else can have it open meanwhile.
    fn open(stop: Arc<AtomicBool>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(format!(r"\\.\Global\{AGENT_V2_PORT_NAME}"))?;
        Ok(Self { file: Arc::new(file), over: Event::new()?, stop })
    }

    /// Reads or writes once, and says how much. It waits until some of it is done, the connection is over or
    /// the agent ends. After either, nothing is begun any more. `None` if nothing was done `until` then.
    fn transfer(&self, buffer: Buffer<'_>, until: Option<Instant>) -> io::Result<Option<usize>> {
        // Also before a call and not only while one waits: on a busy port each is over at once, and the agent
        // would never get to end.
        if self.over.is_set() || self.stop.load(Ordering::SeqCst) {
            return Err(ErrorKind::ConnectionAborted.into());
        }
        let (handle, done) = (self.file.as_raw_handle(), Event::new()?);
        let mut call = OVERLAPPED { hEvent: done.raw(), ..Default::default() };
        let call = &raw mut call;
        let length = |bytes: usize| u32::try_from(bytes).unwrap_or(u32::MAX);
        let is_done = match buffer {
            // SAFETY: the handle is open as long as `self`. The buffer has that length, is borrowed for all
            // of this function, and like `call` and its event it stays where it is until the call is over,
            // which is waited for below. The call is this one's alone.
            Buffer::Read(bytes) => unsafe {
                ReadFile(handle, bytes.as_mut_ptr(), length(bytes.len()), std::ptr::null_mut(), call)
            },
            // SAFETY: as above, and the bytes are only read.
            Buffer::Write(bytes) => unsafe {
                WriteFile(handle, bytes.as_ptr(), length(bytes.len()), std::ptr::null_mut(), call)
            },
        };
        if is_done == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                // It never began, so nothing of it is under way.
                return Err(error);
            }
        }
        let events = [done.raw(), self.over.raw()];
        let mut is_late = false;
        loop {
            let look_at = Instant::now() + STOP_WITHIN;
            let wait_for = milliseconds(Some(until.map_or(look_at, |until| until.min(look_at))));
            // SAFETY: there are as many events as is said, and both are open for all of this function.
            let woke = unsafe { WaitForMultipleObjects(2, events.as_ptr(), 0, wait_for) };
            if woke == WAIT_OBJECT_0 {
                break;
            }
            is_late = woke == WAIT_TIMEOUT && until.is_some_and(|until| Instant::now() >= until);
            if woke != WAIT_TIMEOUT || is_late || self.stop.load(Ordering::SeqCst) {
                // SAFETY: the handle is open, and `call` is still there. If it is over by now, this does
                // nothing.
                unsafe { CancelIoEx(handle, call) };
                break;
            }
        }
        let mut count = 0;
        // SAFETY: as above. It waits until the call is over, cancelled or not, so nothing writes to the
        // buffer or to `call` once this function is left.
        if unsafe { GetOverlappedResult(handle, call, &mut count, 1) } == 0 {
            let error = io::Error::last_os_error();
            let is_given_up = is_late && error.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32);
            return if is_given_up { Ok(None) } else { Err(error) };
        }
        Ok(Some(count as usize))
    }
}

/// Whatever ends a read ends the connection, and the driver has several words for it: that nobody is at the other
/// end, that the port is gone, that the read was cancelled, or no bytes and no error.
fn read_of(read: io::Result<Option<usize>>) -> io::Result<Option<usize>> {
    match read {
        Ok(Some(0)) => Err(ErrorKind::UnexpectedEof.into()),
        Ok(read) => Ok(read),
        Err(error) => Err(io::Error::new(ErrorKind::UnexpectedEof, error)),
    }
}

impl Transport for SerialPort {
    fn read(&self, piece: &mut [u8]) -> io::Result<usize> {
        // Without a time to give up at, there is something or an error.
        read_of(self.transfer(Buffer::Read(piece), None)).map(Option::unwrap_or_default)
    }

    fn write(&self, bytes: &[u8]) -> io::Result<usize> {
        let bytes = &bytes[..bytes.len().min(MOST_WRITTEN)];
        self.transfer(Buffer::Write(bytes), None).map(Option::unwrap_or_default)
    }

    fn shutdown(&self) {
        self.over.set();
        // SAFETY: the handle is open as long as `self`. All that is under way on it is this connection's,
        // and whoever waits for that call still sees it end.
        unsafe { CancelIoEx(self.file.as_raw_handle(), std::ptr::null()) };
    }
}

impl Port for SerialPort {
    fn again(&self) -> io::Result<Self> {
        Ok(Self { file: self.file.clone(), over: Event::new()?, stop: self.stop.clone() })
    }

    fn read_until(&self, piece: &mut [u8], until: Instant) -> io::Result<Option<usize>> {
        read_of(self.transfer(Buffer::Read(piece), Some(until)))
    }

    fn write_until(&self, bytes: &[u8], until: Instant) -> io::Result<Option<usize>> {
        self.transfer(Buffer::Write(&bytes[..bytes.len().min(MOST_WRITTEN)]), Some(until))
    }
}

/// Serves the host's broker on its serial port, in version 2, whenever that is there. The thread ends once
/// `stop` is set, with everything that it ran for the broker. `served` knows whether something runs for it.
/// `None` if there is no thread to be had.
pub fn spawn_serial_listener(stop: Arc<AtomicBool>, served: Arc<Served>) -> Option<thread::JoinHandle<()>> {
    let listener = thread::Builder::new().name("exec serial".to_owned());
    let spawned = listener.spawn(move || {
        listen(&stop, &served, || SerialPort::open(stop.clone()), DEFAULT_MAX_STREAMS, run_command);
    });
    spawned.ok()
}

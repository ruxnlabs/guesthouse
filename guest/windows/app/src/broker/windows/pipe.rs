//! The broker's pipes: an instance made with its rules, reads and writes with deadlines, who is at the
//! other end, and an endpoint that listens on a name. Every read and write is overlapped, and waits
//! also for the pipe to be closed from another thread, as when a helper is replaced, which calls it
//! off; the handle itself goes once nothing uses it.

use super::super::ReadSome;
use super::{Log, wide};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, RevertToSelf, SECURITY_ATTRIBUTES, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX, ReadFile,
    WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientSessionId, ImpersonateNamedPipeClient,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, INFINITE, OpenThreadToken, SetEvent, WaitForMultipleObjects,
    WaitForSingleObject,
};

const BUFFER: u32 = 64 * 1024;

/// An event of Windows', closed when it goes.
pub struct Event(HANDLE);
// SAFETY: a kernel handle isn't tied to the thread that made it, and events may be waited for and
// set from any thread.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Event {
    /// A manual-reset event, not set.
    pub fn new() -> Result<Self, u32> {
        // SAFETY: an unnamed event with default security.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            // SAFETY: reads the calling thread's last error.
            return Err(unsafe { GetLastError() });
        }
        Ok(Self(handle))
    }

    pub fn set(&self) {
        // SAFETY: the event is open while self is.
        unsafe { SetEvent(self.0) };
    }

    /// Waits for it to be set, up to the time given; true when it was.
    pub fn wait(&self, wait: Duration) -> bool {
        // SAFETY: as above.
        unsafe { WaitForSingleObject(self.0, millis(Some(wait))) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: made by `new` and closed only here.
        unsafe { CloseHandle(self.0) };
    }
}

fn millis(wait: Option<Duration>) -> u32 {
    wait.map_or(INFINITE, |wait| u32::try_from(wait.as_millis()).unwrap_or(INFINITE - 1).min(INFINITE - 1))
}

/// What an overlapped call came to.
enum Io {
    Done(u32),
    Failed(u32),
    TimedOut,
    /// The pipe was closed, or the other event was set, before it ended.
    Woken,
}

struct Use {
    closed: bool,
    users: usize,
    open: bool,
}

struct Inner {
    handle: HANDLE,
    closing: Event,
    state: Mutex<Use>,
}
// SAFETY: as for `Event`; the handle is closed only once nothing is using it (`Pipe::using`).
unsafe impl Send for Inner {}
// SAFETY: as above.
unsafe impl Sync for Inner {}

impl Drop for Inner {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        if state.open {
            // SAFETY: the pipe is still open, and nothing else has it now.
            unsafe { CloseHandle(self.handle) };
        }
    }
}

/// The server's end of one instance of a pipe, which threads share. Closing it calls off whatever is
/// under way on it, and nothing more is done with it; the handle goes once the last call has ended.
#[derive(Clone)]
pub struct Pipe(Arc<Inner>);

impl Pipe {
    /// An instance of the pipe with these rules; the first with FILE_FLAG_FIRST_PIPE_INSTANCE, which
    /// fails if any program has the name already.
    pub fn make(name: &str, sddl: &str, first: bool) -> Result<Self, u32> {
        let closing = Event::new()?;
        let rules = wide(sddl);
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the text ends with a nul; the descriptor is written by the call and freed below.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                rules.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if made == 0 {
            // SAFETY: reads the calling thread's last error.
            return Err(unsafe { GetLastError() });
        }
        let security = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let path = wide(&format!(r"\\.\pipe\{name}"));
        let mode =
            PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | if first { FILE_FLAG_FIRST_PIPE_INSTANCE } else { 0 };
        // SAFETY: the name ends with a nul, and the rules live until after the call.
        let (handle, error) = unsafe {
            let handle = CreateNamedPipeW(
                path.as_ptr(),
                mode,
                PIPE_REJECT_REMOTE_CLIENTS,
                PIPE_UNLIMITED_INSTANCES,
                BUFFER,
                BUFFER,
                0,
                &security,
            );
            let error = GetLastError();
            LocalFree(descriptor);
            (handle, error)
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(error);
        }
        Ok(Self(Arc::new(Inner {
            handle,
            closing,
            state: Mutex::new(Use { closed: false, users: 0, open: true }),
        })))
    }

    /// Calls `call` with the handle, unless the pipe was closed; it stays open until the call ends.
    fn using<R>(&self, call: impl FnOnce(HANDLE) -> R) -> Option<R> {
        {
            let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed {
                return None;
            }
            state.users += 1;
        }
        let result = call(self.0.handle);
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.users -= 1;
        if state.closed && state.users == 0 && state.open {
            state.open = false;
            // SAFETY: the pipe is open and nothing uses it now.
            unsafe { CloseHandle(self.0.handle) };
        }
        Some(result)
    }

    /// Closes the pipe: what is under way on it is called off, and the other end sees it go.
    pub fn close(&self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return;
        }
        state.closed = true;
        self.0.closing.set();
        if state.users == 0 && state.open {
            state.open = false;
            // SAFETY: as in `using`.
            unsafe { CloseHandle(self.0.handle) };
        }
    }

    /// Starts an overlapped call and waits for it, for the time given, for the pipe to be closed or
    /// for `also`. What doesn't end in time is called off, and waited for, before this returns, so
    /// the buffer and OVERLAPPED it had are free again.
    fn overlapped(
        &self,
        wait: Option<Duration>,
        also: Option<&Event>,
        start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> Io {
        let Ok(done) = Event::new() else { return Io::Failed(0) };
        self.using(|handle| {
            // SAFETY: OVERLAPPED is plain data, and all of it zero is its empty state.
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = done.0;
            let started = start(handle, &mut overlapped);
            // SAFETY: reads the calling thread's last error.
            let error = unsafe { GetLastError() };
            if started == 0 && error != ERROR_IO_PENDING {
                return Io::Failed(error);
            }
            let mut events = vec![done.0, self.0.closing.0];
            if let Some(also) = also {
                events.push(also.0);
            }
            // SAFETY: the events are open.
            let woke =
                unsafe { WaitForMultipleObjects(events.len() as u32, events.as_ptr(), 0, millis(wait)) };
            let mut count = 0u32;
            if woke == WAIT_OBJECT_0 {
                // SAFETY: the call ended; this reads how.
                if unsafe { GetOverlappedResult(handle, &overlapped, &mut count, 1) } == 0 {
                    // SAFETY: reads the calling thread's last error.
                    return Io::Failed(unsafe { GetLastError() });
                }
                return Io::Done(count);
            }
            // SAFETY: calls off this call alone, and waits for it to end, as it does at once.
            unsafe {
                CancelIoEx(handle, &overlapped);
                GetOverlappedResult(handle, &overlapped, &mut count, 1);
            }
            if woke == WAIT_TIMEOUT { Io::TimedOut } else { Io::Woken }
        })
        .unwrap_or(Io::Woken)
    }

    /// Waits for a client, until `stop` is set. Nothing when it was; an error of Windows' when the
    /// wait failed.
    pub fn connect(&self, stop: &Event) -> Option<Result<(), u32>> {
        // SAFETY: the OVERLAPPED is the one `overlapped` keeps until the call has ended.
        match self.overlapped(None, Some(stop), |handle, overlapped| unsafe {
            ConnectNamedPipe(handle, overlapped)
        }) {
            Io::Done(_) | Io::Failed(ERROR_PIPE_CONNECTED) => Some(Ok(())),
            Io::Failed(error) => Some(Err(error)),
            Io::TimedOut | Io::Woken => None,
        }
    }

    /// Writes all of it within the time, or gives up on the pipe: false, with the pipe closed when
    /// the time ran out.
    pub fn write_all(&self, bytes: &[u8], wait: Duration) -> bool {
        let by = Instant::now() + wait;
        let mut at = 0;
        while at < bytes.len() {
            let piece = &bytes[at..];
            let left = by.saturating_duration_since(Instant::now());
            // SAFETY: the piece and OVERLAPPED live until `overlapped` has the call ended.
            let io = self.overlapped(Some(left), None, |handle, overlapped| unsafe {
                WriteFile(handle, piece.as_ptr(), piece.len() as u32, std::ptr::null_mut(), overlapped)
            });
            match io {
                Io::Done(count) if count > 0 => at += count as usize,
                Io::TimedOut => {
                    self.close();
                    return false;
                }
                _ => return false,
            }
        }
        true
    }

    /// Waits until the client has read all that was written to it.
    pub fn drain(&self) {
        // SAFETY: the pipe is open while `using` runs this.
        self.using(|handle| unsafe { FlushFileBuffers(handle) });
    }

    /// The session Windows records for the client's end.
    pub fn client_session(&self) -> Option<u32> {
        let mut session = 0u32;
        // SAFETY: as in `drain`; the number is written by the call.
        let found = self.using(|handle| unsafe { GetNamedPipeClientSessionId(handle, &mut session) })?;
        (found != 0).then_some(session)
    }

    /// The account of the process at the other end, through its token, which a pipe has after the
    /// server has read from it.
    pub fn client_sid(&self) -> Option<String> {
        self.using(|handle| {
            // SAFETY: the impersonation is ended on this thread before anything else is done here.
            if unsafe { ImpersonateNamedPipeClient(handle) } == 0 {
                return None;
            }
            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: as above; the token is written by the call, and closed below.
            let opened = unsafe {
                let opened = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut token);
                RevertToSelf();
                opened
            };
            if opened == 0 {
                return None;
            }
            let sid = super::session::token_sid(token);
            // SAFETY: opened above.
            unsafe { CloseHandle(token) };
            sid
        })
        .flatten()
    }
}

impl ReadSome for Pipe {
    fn read_some(&mut self, buffer: &mut [u8], wait: Option<Duration>) -> Option<usize> {
        let length = buffer.len() as u32;
        let target = buffer.as_mut_ptr();
        // SAFETY: the buffer and OVERLAPPED live until `overlapped` has the call ended.
        let io = self.overlapped(wait, None, |handle, overlapped| unsafe {
            ReadFile(handle, target, length, std::ptr::null_mut(), overlapped)
        });
        match io {
            Io::Done(count) => Some(count as usize),
            Io::TimedOut => {
                self.close();
                None
            }
            Io::Failed(_) | Io::Woken => None,
        }
    }
}

/// What serves a connection: the pipe, and what it calls once the connection no longer counts
/// against the most served at once.
pub type Serve = Arc<dyn Fn(Pipe, &Admission) + Send + Sync>;

/// A connection that counts against an endpoint's most, until it is admitted, once.
pub struct Admission {
    busy: Arc<AtomicUsize>,
    released: AtomicBool,
}

impl Admission {
    pub fn admit(&self) {
        if !self.released.swap(true, Ordering::SeqCst) {
            self.busy.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// A pipe the service listens on: the first instance, made when this is, then one more before each
/// that connects is served, so the name is never without one. Each connection is served by a thread
/// of its own, up to the most at once; one past that is let go at once.
pub struct Endpoint {
    pub name: String,
    stopping: Arc<AtomicBool>,
    stop: Arc<Event>,
}

/// How long the listener waits after a pipe could not be made or waited on.
const AGAIN: Duration = Duration::from_millis(2000);

impl Endpoint {
    pub fn new(
        name: String,
        security: &'static str,
        most: usize,
        serve: Serve,
        log: Log,
    ) -> Result<Self, u32> {
        let first = Pipe::make(&name, security, true)?;
        let stop = Arc::new(Event::new()?);
        let stopping = Arc::new(AtomicBool::new(false));
        let listener = Listener {
            name: name.clone(),
            security,
            most,
            serve,
            log,
            stopping: Arc::clone(&stopping),
            stop: Arc::clone(&stop),
            busy: Arc::new(AtomicUsize::new(0)),
        };
        std::thread::spawn(move || listener.listen(first));
        Ok(Self { name, stopping, stop })
    }

    /// The listener ends, with the instance that waits; connections being served go on.
    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.stop.set();
    }
}

struct Listener {
    name: String,
    security: &'static str,
    most: usize,
    serve: Serve,
    log: Log,
    stopping: Arc<AtomicBool>,
    stop: Arc<Event>,
    busy: Arc<AtomicUsize>,
}

impl Listener {
    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn listen(&self, first: Pipe) {
        let mut waiting = Some(first);
        let mut said = false;
        while !self.stopping() {
            let result =
                match waiting.clone().map_or_else(|| Pipe::make(&self.name, self.security, false), Ok) {
                    Ok(pipe) => {
                        waiting = Some(pipe.clone());
                        said = false;
                        match pipe.connect(&self.stop) {
                            None => break,
                            Some(result) => result,
                        }
                    }
                    Err(error) => Err(error),
                };
            if let Err(error) = result {
                waiting = None;
                if !said && !self.stopping() {
                    (self.log)(&format!(
                        "a pipe could not be made: {}",
                        std::io::Error::from_raw_os_error(error as i32)
                    ));
                }
                said = true;
                self.stop.wait(AGAIN);
                continue;
            }
            let Some(connected) = waiting.take() else { continue };
            // The next one is there before this one is served, so the name is never without one.
            waiting = Pipe::make(&self.name, self.security, false).ok();
            if self.stopping() || self.busy.fetch_add(1, Ordering::SeqCst) + 1 > self.most {
                if !self.stopping() {
                    self.busy.fetch_sub(1, Ordering::SeqCst);
                }
                connected.close();
                continue;
            }
            let serve = Arc::clone(&self.serve);
            let log = Arc::clone(&self.log);
            let admission = Admission { busy: Arc::clone(&self.busy), released: AtomicBool::new(false) };
            std::thread::spawn(move || {
                let pipe = connected.clone();
                let served =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| serve(connected, &admission)));
                if served.is_err() {
                    log("a connection ended: its thread failed");
                    pipe.close();
                }
                admission.admit();
            });
        }
        if let Some(pipe) = waiting {
            pipe.close();
        }
    }
}

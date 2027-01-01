//! What the broker's Windows side shares: handles that close themselves, events, and rules for what it
//! makes.

use std::io::{Error, Result};
use std::os::windows::io::AsRawHandle;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Threading::{
    CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, ResetEvent, SetEvent, WaitForSingleObject,
};

/// A handle, closed once with this. What uses one on several threads shares it, so it stays open, and
/// its number its own, until the last of them is done.
pub struct Owned(HANDLE);
// SAFETY: a kernel handle isn't tied to the thread that made it.
unsafe impl Send for Owned {}
// SAFETY: as above; Windows takes calls with one handle from several threads.
unsafe impl Sync for Owned {}

impl Owned {
    /// Takes over what a call gave back, or the error it left when that is no handle.
    pub fn new(handle: HANDLE) -> Result<Self> {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        Ok(Self(handle))
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle is this one's alone, and is closed here only.
        unsafe { CloseHandle(self.0) };
    }
}

/// An event that stays set until a call that uses it takes it back.
pub struct Event(Owned);

impl Event {
    pub fn new() -> Result<Self> {
        // SAFETY: an unnamed event with default rules.
        Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) }).map(Self)
    }

    /// The same with a name, for another process to [`open`](Self::open). An error if there is one already,
    /// whoever made that.
    pub fn with_name(name: &str) -> Result<Self> {
        let name = wide(name);
        // SAFETY: the name ends with a nul, and the rules are the default ones of this process's user.
        let event = Owned::new(unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) });
        // It says so beside a handle that is as good as any.
        let why = Error::last_os_error();
        let event = event?;
        if why.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32) { Err(why) } else { Ok(Self(event)) }
    }

    /// Like [`with_name`](Self::with_name), but with explicit SDDL security rules so unprivileged
    /// accounts cannot open or signal the named event.
    pub fn with_name_and_rules(name: &str, rules: &str) -> Result<Self> {
        let (event, was_there) = Self::named(name, rules)?;
        if was_there { Err(Error::from_raw_os_error(ERROR_ALREADY_EXISTS as i32)) } else { Ok(event) }
    }

    /// The same, but one that is there already is as good, with the rules and the state it has.
    pub fn with_name_and_rules_or_there(name: &str, rules: &str) -> Result<Self> {
        Self::named(name, rules).map(|(event, _)| event)
    }

    /// The event, and whether it was there before.
    fn named(name: &str, rules: &str) -> Result<(Self, bool)> {
        let name = wide(name);
        let rules = Rules::new(rules)?;
        let attributes = rules.attributes();
        // SAFETY: the name ends with a nul, and `rules` outlives `CreateEventW`.
        let event = Owned::new(unsafe { CreateEventW(&attributes, 1, 0, name.as_ptr()) });
        let was_there = Error::last_os_error().raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32);
        event.map(|event| (Self(event), was_there))
    }

    /// Another process's, only to be set.
    pub fn open(name: &str) -> Result<Self> {
        let name = wide(name);
        // SAFETY: the name ends with a nul.
        Owned::new(unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) }).map(Self)
    }

    /// Whether a named event currently exists (`false` on `ERROR_FILE_NOT_FOUND`), closing any probe
    /// handle immediately so this check never extends the event's lifetime.
    pub fn exists(name: &str) -> Result<bool> {
        let name = wide(name);
        // SAFETY: the name ends with a nul.
        match Owned::new(unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) }) {
            Ok(_handle) => Ok(true),
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(false),
            Err(err) => Err(err),
        }
    }

    /// Whether a named event exists and is currently signaled, closing the probe handle immediately
    /// so checking readiness never keeps a named event alive past its owner's exit.
    pub fn is_signaled(name: &str) -> Result<bool> {
        let name = wide(name);
        // SAFETY: the name ends with a nul.
        match Owned::new(unsafe { OpenEventW(SYNCHRONIZE, 0, name.as_ptr()) }) {
            Ok(handle) => {
                // SAFETY: `handle` is open with `SYNCHRONIZE` access.
                Ok(unsafe { WaitForSingleObject(handle.raw(), 0) == WAIT_OBJECT_0 })
            }
            Err(err) if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0.raw()
    }

    pub fn set(&self) {
        let _ = self.try_set();
    }

    pub fn reset(&self) {
        // SAFETY: the event is open as long as `self`.
        unsafe { ResetEvent(self.raw()) };
    }

    /// The same for one that Windows may refuse, as another process's.
    pub fn try_set(&self) -> Result<()> {
        // SAFETY: the event is open as long as `self`.
        if unsafe { SetEvent(self.raw()) } == 0 { Err(Error::last_os_error()) } else { Ok(()) }
    }

    /// Whether it is set, waiting for that until then.
    pub fn is_set_by(&self, until: Instant) -> bool {
        // SAFETY: as in `set`.
        unsafe { WaitForSingleObject(self.raw(), milliseconds(Some(until))) == WAIT_OBJECT_0 }
    }

    pub fn is_set(&self) -> bool {
        self.is_set_by(Instant::now())
    }

    /// Waits for as long as that takes. False if Windows can't.
    pub fn wait(&self) -> bool {
        // SAFETY: as in `set`.
        unsafe { WaitForSingleObject(self.raw(), INFINITE) == WAIT_OBJECT_0 }
    }
}

/// What is left until then, as Windows' waits take it: never too short, and without end for none.
pub fn milliseconds(until: Option<Instant>) -> u32 {
    let Some(until) = until else { return INFINITE };
    let left = until.saturating_duration_since(Instant::now());
    u32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(INFINITE).min(INFINITE - 1)
}

/// Outcome of waiting for a Windows thread handle to finish within a bounded timeout.
pub enum JoinResult {
    Joined(bool),
    TimedOut(JoinHandle<()>),
}

/// Waits at most `within` for `handle` to finish, joining it cleanly on completion or returning
/// the handle untouched on timeout so callers never block past their shutdown budget.
pub fn join_within(handle: JoinHandle<()>, within: Duration) -> JoinResult {
    let wait_ms = if within.is_zero() {
        0
    } else {
        u32::try_from(within.as_nanos().div_ceil(1_000_000)).unwrap_or(INFINITE).min(INFINITE - 1)
    };
    // SAFETY: `handle` remains alive across `WaitForSingleObject`.
    let woke = unsafe { WaitForSingleObject(handle.as_raw_handle(), wait_ms) };
    if woke == WAIT_OBJECT_0 {
        JoinResult::Joined(handle.join().is_ok())
    } else {
        JoinResult::TimedOut(handle)
    }
}

/// The rules of a pipe or a key, from their text.
pub struct Rules(PSECURITY_DESCRIPTOR);

impl Rules {
    pub fn new(text: &str) -> Result<Self> {
        let text = wide(text);
        let mut rules: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: the text ends with a nul; the rules are written by the call and freed on drop.
        let made = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut rules,
                std::ptr::null_mut(),
            )
        };
        if made == 0 { Err(Error::last_os_error()) } else { Ok(Self(rules)) }
    }

    /// For a call that makes something with these rules, which no program started here inherits. Good
    /// as long as `self`.
    pub fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        }
    }
}

impl Drop for Rules {
    fn drop(&mut self) {
        // SAFETY: Windows allocated them with LocalAlloc, and they are freed here only.
        unsafe { LocalFree(self.0) };
    }
}

/// Text as Windows takes it, with its nul.
pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// Text up to its nul, or all of it.
pub fn narrow(text: &[u16]) -> String {
    let end = text.iter().position(|&unit| unit == 0).unwrap_or(text.len());
    String::from_utf16_lossy(&text[..end])
}

/// The text a nul ends at this address, or nothing for no address.
///
/// # Safety
/// The address is null, or is of text that ends with a nul and stays there during the call.
pub unsafe fn text_at(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: every unit up to the nul is the text's, as the caller promises.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

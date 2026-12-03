//! The helper as the system, so it reaches every desktop of the session: the sign-in screen and a
//! UAC prompt are Windows' secure desktop, which a program of the user's, even elevated, can't
//! type into or see (seen 2026-12-03: the viewer stopped taking clicks at both). Started at boot as
//! the system by a scheduled task with `--follow-session`, it starts itself again in the console
//! session as the system, and again whenever that session changes (a sign-out, a switch of
//! user). Each thread that types or draws follows the input desktop first ([`follow_input_desktop`]).

use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary,
    TokenSessionId,
};
use windows_sys::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, GetUserObjectInformationW, HDESK, OpenInputDesktop, SetThreadDesktop,
    UOI_NAME,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken, PROCESS_INFORMATION,
    STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};

/// What follows the session: the helper's own path with this, as the scheduled task starts it.
pub const FOLLOW_SESSION: &str = "--follow-session";
/// How often the console session is looked at, and how soon a helper that ended is started again.
const LOOK: Duration = Duration::from_millis(500);
/// No console session (between a sign-out and the sign-in screen).
const NO_SESSION: u32 = 0xFFFF_FFFF;
/// Everything a thread may do with a desktop: read and write it, inject into it, switch to it.
const DESKTOP_ALL: DESKTOP_ACCESS_FLAGS = 0x01FF;

thread_local! {
    /// The desktop this thread was last put on, closed when it moves on.
    static ON: std::cell::Cell<HDESK> = const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Puts this thread on the desktop that takes input now: the user's, the sign-in screen's or a UAC
/// prompt's. Only the system may open the secure one; for anyone else this leaves the thread where
/// it was. The thread must have no windows or hooks of its own.
pub fn follow_input_desktop() {
    // SAFETY: a desktop handle opened, set as this thread's, and the one before it closed; on any
    // failure the new handle is closed and the thread stays where it was.
    unsafe {
        let desktop = OpenInputDesktop(0, 0, DESKTOP_ALL);
        if desktop.is_null() {
            return;
        }
        if SetThreadDesktop(desktop) == 0 {
            CloseDesktop(desktop);
            return;
        }
        let before = ON.with(|on| on.replace(desktop));
        if !before.is_null() {
            CloseDesktop(before);
        }
    }
}

/// The name of the desktop this thread is on ("Default", "Winlogon"), as last followed.
pub fn desktop_name() -> Option<String> {
    let desktop = ON.with(std::cell::Cell::get);
    if desktop.is_null() {
        return None;
    }
    let mut name = [0u16; 64];
    let mut needed = 0u32;
    // SAFETY: fills the buffer given with the desktop's name, a handle this thread holds.
    let read = unsafe {
        GetUserObjectInformationW(
            desktop,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            (name.len() * 2) as u32,
            &mut needed,
        )
    };
    (read != 0).then(|| {
        let end = name.iter().position(|&unit| unit == 0).unwrap_or(name.len());
        String::from_utf16_lossy(&name[..end])
    })
}

/// Keeps one helper running as the system in the console session, for as long as this runs.
pub fn follow_session(log: &dyn Fn(&str)) -> ! {
    let mut running: Option<(u32, HANDLE)> = None;
    loop {
        // SAFETY: a plain query.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        if let Some((in_session, process)) = running {
            // SAFETY: waits on a process handle this owns.
            let ended = unsafe { WaitForSingleObject(process, LOOK.as_millis() as u32) } == WAIT_OBJECT_0;
            if !ended && in_session == session {
                continue;
            }
            if !ended {
                log(&format!("the console session is now {session}: the helper in {in_session} goes"));
                // SAFETY: ends and waits for the helper this started, then lets go of its handle.
                unsafe {
                    TerminateProcess(process, 0);
                    WaitForSingleObject(process, 5000);
                }
            } else {
                log(&format!("the helper in session {in_session} ended"));
            }
            // SAFETY: the handle is this one's own.
            unsafe { CloseHandle(process) };
            running = None;
        }
        if session == NO_SESSION {
            std::thread::sleep(LOOK);
            continue;
        }
        match start_in(session) {
            Ok(process) => {
                log(&format!("a helper started in session {session}"));
                running = Some((session, process));
            }
            Err(error) => {
                log(&format!("a helper couldn't start in session {session}: {error}"));
                std::thread::sleep(LOOK * 4);
            }
        }
    }
}

/// Starts this program, with no arguments, as the system in `session` on its interactive desktop.
fn start_in(session: u32) -> Result<HANDLE, String> {
    let program = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut line: Vec<u16> = format!("\"{}\"", program.display()).encode_utf16().chain([0]).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain([0]).collect();
    // SAFETY: this process's token duplicated as a primary token, moved to `session` (the system
    // may), a process started with it, and every handle but the process's closed.
    unsafe {
        let mut own: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own) == 0 {
            return Err(format!("this process's token: {}", std::io::Error::last_os_error()));
        }
        let mut token: HANDLE = std::ptr::null_mut();
        let duplicated = DuplicateTokenEx(
            own,
            TOKEN_ALL_ACCESS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        );
        CloseHandle(own);
        if duplicated == 0 {
            return Err(format!("a copy of the token: {}", std::io::Error::last_os_error()));
        }
        let moved =
            SetTokenInformation(token, TokenSessionId, (&raw const session).cast(), size_of::<u32>() as u32);
        if moved == 0 {
            let error = std::io::Error::last_os_error();
            CloseHandle(token);
            return Err(format!("the token's session: {error}"));
        }
        let mut startup: STARTUPINFOW = std::mem::zeroed();
        startup.cb = size_of::<STARTUPINFOW>() as u32;
        startup.lpDesktop = desktop.as_mut_ptr();
        let mut information: PROCESS_INFORMATION = std::mem::zeroed();
        let started = CreateProcessAsUserW(
            token,
            std::ptr::null(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &startup,
            &mut information,
        );
        let error = std::io::Error::last_os_error();
        CloseHandle(token);
        if started == 0 {
            return Err(format!("starting it: {error}"));
        }
        CloseHandle(information.hThread);
        Ok(information.hProcess)
    }
}

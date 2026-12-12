//! What the broker asks Windows of the sessions: who is signed in to each and which is at the
//! console, the account and logon of a token, an account's name, and starting a program in a session
//! as its user.

use super::super::{SessionEntry, state_name};
use super::{from_wide, wide};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows_sys::Win32::Security::{
    GetTokenInformation, LookupAccountSidW, PSID, SID_NAME_USE, TOKEN_STATISTICS, TOKEN_USER,
    TokenStatistics, TokenUser,
};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{
    WTS_CURRENT_SERVER_HANDLE, WTS_INFO_CLASS, WTS_SESSION_INFOW, WTSDomainName, WTSEnumerateSessionsW,
    WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSQuerySessionInformationW, WTSQueryUserToken, WTSUserName,
};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTUPINFOW,
};

/// The session at Windows' console, or -1 when none is.
pub fn console_session() -> i32 {
    // SAFETY: takes nothing.
    unsafe { WTSGetActiveConsoleSessionId() as i32 }
}

/// The account a token is of.
pub fn token_sid(token: HANDLE) -> Option<String> {
    let mut size = 0u32;
    // SAFETY: asks only for the size.
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut size) };
    if size == 0 {
        return None;
    }
    // Kept in u64s so TOKEN_USER is aligned in it.
    let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
    // SAFETY: the buffer holds `size` bytes.
    if unsafe { GetTokenInformation(token, TokenUser, buffer.as_mut_ptr().cast(), size, &mut size) } == 0 {
        return None;
    }
    // SAFETY: the call filled the buffer with a TOKEN_USER, whose SID is in the same buffer.
    let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    sid_text(sid)
}

fn sid_text(sid: PSID) -> Option<String> {
    let mut text = std::ptr::null_mut();
    // SAFETY: the SID is valid; the text is written by the call and freed here.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut text) == 0 {
            return None;
        }
        let said = from_wide(text);
        LocalFree(text.cast());
        Some(said)
    }
}

/// The logon a token is of, which a sign-in has new.
pub fn token_logon(token: HANDLE) -> i64 {
    // SAFETY: plain data, filled by the call.
    let mut statistics: TOKEN_STATISTICS = unsafe { std::mem::zeroed() };
    let mut size = 0u32;
    // SAFETY: the struct is as big as the size given.
    let got = unsafe {
        GetTokenInformation(
            token,
            TokenStatistics,
            (&mut statistics as *mut TOKEN_STATISTICS).cast(),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut size,
        )
    };
    if got == 0 {
        return 0;
    }
    let logon = statistics.AuthenticationId;
    (i64::from(logon.HighPart) << 32) | i64::from(logon.LowPart)
}

/// Windows' own token for the user signed in to a session, closed when it goes.
struct UserToken(HANDLE);

impl UserToken {
    fn of(session: i32) -> Result<Self, u32> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the token is written by the call.
        if unsafe { WTSQueryUserToken(session as u32, &mut token) } == 0 {
            // SAFETY: reads the calling thread's last error.
            return Err(unsafe { GetLastError() });
        }
        Ok(Self(token))
    }
}

impl Drop for UserToken {
    fn drop(&mut self) {
        // SAFETY: opened by `of`.
        unsafe { CloseHandle(self.0) };
    }
}

/// The account signed in to a session and its logon, by Windows' own token for it; nothing when
/// nobody is.
pub fn user(session: i32) -> Option<(String, i64)> {
    if session < 0 {
        return None;
    }
    let token = UserToken::of(session).ok()?;
    let sid = token_sid(token.0)?;
    Some((sid, token_logon(token.0)))
}

/// Starts a program in a session, as its user with that user's ordinary rights, on the user's
/// desktop, as Windows starts what the Run key names. Says why not when it didn't start.
pub fn launch(session: i32, program: &str, command_line: &str) -> Result<(), String> {
    let token =
        UserToken::of(session).map_err(|error| format!("no one is signed in to it, error {error}"))?;
    let mut environment = std::ptr::null_mut();
    // Without the user's own environment the helper would have the service's, SYSTEM's.
    // SAFETY: the block is written by the call and destroyed below.
    if unsafe { CreateEnvironmentBlock(&mut environment, token.0, 0) } == 0 {
        // SAFETY: reads the calling thread's last error.
        return Err(format!("no environment of the user's, error {}", unsafe { GetLastError() }));
    }
    let application = wide(program);
    let mut line = wide(command_line);
    let mut desktop = wide(r"winsta0\default");
    // The program's folder, and the root of a drive as C:\ and not C:.
    let mut folder = program[..program.rfind(['\\', '/']).unwrap_or(0)].to_owned();
    if folder.ends_with(':') {
        folder.push('\\');
    }
    let folder = wide(&folder);
    // SAFETY: plain data; all zero is empty.
    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = size_of::<STARTUPINFOW>() as u32;
    startup.lpDesktop = desktop.as_mut_ptr();
    // SAFETY: plain data, filled by the call.
    let mut started: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: every text ends with a nul and lives until after the call; the command line may be
    // written to, as it is its own copy.
    unsafe {
        let made = CreateProcessAsUserW(
            token.0,
            application.as_ptr(),
            line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_UNICODE_ENVIRONMENT,
            environment,
            if folder.len() > 1 { folder.as_ptr() } else { std::ptr::null() },
            &startup,
            &mut started,
        );
        let error = GetLastError();
        DestroyEnvironmentBlock(environment);
        if made == 0 {
            Err(format!("error {error}"))
        } else {
            CloseHandle(started.hThread);
            CloseHandle(started.hProcess);
            Ok(())
        }
    }
}

/// An account's name, as DOMAIN\name, or its SID when Windows can't say.
pub fn account_name(sid: &str) -> String {
    let text = wide(sid);
    let mut binary: PSID = std::ptr::null_mut();
    // SAFETY: the text ends with a nul; the SID is written by the call and freed below.
    if unsafe { ConvertStringSidToSidW(text.as_ptr(), &mut binary) } == 0 {
        return sid.to_owned();
    }
    let name = lookup(binary);
    // SAFETY: made by ConvertStringSidToSidW.
    unsafe { LocalFree(binary.cast()) };
    name.unwrap_or_else(|| sid.to_owned())
}

fn lookup(sid: PSID) -> Option<String> {
    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    for _ in 0..2 {
        let (mut name_size, mut domain_size) = (name.len() as u32, domain.len() as u32);
        let mut kind: SID_NAME_USE = 0;
        // SAFETY: each buffer holds as many characters as its size says.
        let found = unsafe {
            LookupAccountSidW(
                std::ptr::null(),
                sid,
                name.as_mut_ptr(),
                &mut name_size,
                domain.as_mut_ptr(),
                &mut domain_size,
                &mut kind,
            )
        };
        if found != 0 {
            let name = String::from_utf16_lossy(&name[..name_size as usize]);
            let domain = String::from_utf16_lossy(&domain[..domain_size as usize]);
            return Some(if domain.is_empty() { name } else { format!("{domain}\\{name}") });
        }
        if name_size as usize <= name.len() && domain_size as usize <= domain.len() {
            return None;
        }
        name.resize(name_size as usize + 1, 0);
        domain.resize(domain_size as usize + 1, 0);
    }
    None
}

/// Windows' list of sessions, each with its state and who is signed in to it, if anyone.
pub fn list() -> Vec<SessionEntry> {
    let mut found = Vec::new();
    let mut sessions: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the list is written by the call and freed below.
    if unsafe { WTSEnumerateSessionsW(WTS_CURRENT_SERVER_HANDLE, 0, 1, &mut sessions, &mut count) } == 0 {
        return found;
    }
    // SAFETY: Windows gave `count` of them.
    let infos = unsafe { std::slice::from_raw_parts(sessions, count as usize) };
    for info in infos {
        let id = info.SessionId as i32;
        let user = query(info.SessionId, WTSUserName);
        let domain = query(info.SessionId, WTSDomainName);
        let user = if user.is_empty() {
            String::new()
        } else if domain.is_empty() {
            user
        } else {
            format!("{domain}\\{user}")
        };
        found.push(SessionEntry { id, state: state_name(info.State), user });
    }
    // SAFETY: made by WTSEnumerateSessionsW.
    unsafe { WTSFreeMemory(sessions.cast()) };
    found
}

fn query(session: u32, kind: WTS_INFO_CLASS) -> String {
    let mut buffer = std::ptr::null_mut();
    let mut size = 0u32;
    // SAFETY: the text is written by the call and freed below.
    unsafe {
        if WTSQuerySessionInformationW(WTS_CURRENT_SERVER_HANDLE, session, kind, &mut buffer, &mut size) == 0
        {
            return String::new();
        }
        let text = from_wide(buffer);
        WTSFreeMemory(buffer.cast());
        text
    }
}

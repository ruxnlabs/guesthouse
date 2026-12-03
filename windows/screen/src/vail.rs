//! Becoming a VM's display process ("VAIL" in dxgkrnl's names): once registered, what a Linux guest
//! shares with its host (dxgkrnl's share-with-host) arrives as handles in this process. Windows
//! lets only a token holding the group `NT VIRTUAL MACHINE\Virtual Machines` register
//! (`notes/windows-host-native-screen.md` in the lab). [`register`] asks as this process is;
//! [`register_as_worker`] borrows the VM's worker process's token for that one call, which needs an
//! elevated administrator: a way to try the path, not the product's (that is a helper started with
//! such a token).

use std::ffi::c_void;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    AdjustTokenPrivileges, DuplicateTokenEx, GetTokenInformation, LookupPrivilegeValueW, RevertToSelf,
    SE_PRIVILEGE_ENABLED, SecurityImpersonation, TOKEN_ADJUST_PRIVILEGES, TOKEN_DUPLICATE, TOKEN_IMPERSONATE,
    TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER, TokenImpersonation, TokenUser,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, SetThreadToken,
};
use windows::core::{GUID, PWSTR, s, w};

type Register = unsafe extern "system" fn(*const GUID) -> i32;

/// Registers this process as the VM's display process, as it is. The NTSTATUS on failure:
/// 0xC0000022 is a token without the VM group, 0xC01E0011 a VM with no display object.
pub fn register(vm: u128) -> Result<(), i32> {
    // SAFETY: gdi32's export, called with a GUID that lives for the call.
    unsafe {
        let gdi = LoadLibraryW(w!("gdi32.dll")).map_err(|_| 0xC000_0135_u32 as i32)?;
        let found = GetProcAddress(gdi, s!("D3DKMTRegisterVailProcess")).ok_or(0xC000_0139_u32 as i32)?;
        let register: Register = std::mem::transmute(found);
        let guid = GUID::from_u128(vm);
        match register(&guid) {
            0 => Ok(()),
            status => Err(status),
        }
    }
}

/// As [`register`], while impersonating the VM's worker (vmwp.exe running as the VM's own SID),
/// whose token has the VM group. Opening the worker's token needs SYSTEM, which is borrowed from
/// winlogon.exe; both impersonations end before this returns.
pub fn register_as_worker(vm: u128) -> Result<(), String> {
    enable_privilege(w!("SeDebugPrivilege"));
    let sid = vm_sid(vm);
    let worker = with_system(|| find_worker(&sid)).ok_or(format!("no worker runs as {sid}"))?;
    // SAFETY: the token is ours to duplicate and impersonate; impersonation is reverted below.
    unsafe {
        let mut impersonation = HANDLE::default();
        DuplicateTokenEx(
            worker,
            TOKEN_IMPERSONATE | TOKEN_QUERY,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut impersonation,
        )
        .map_err(|error| format!("duplicating the worker's token: {error}"))?;
        let _ = CloseHandle(worker);
        SetThreadToken(None, Some(impersonation))
            .map_err(|error| format!("impersonating the worker: {error}"))?;
        let result = register(vm);
        let _ = RevertToSelf();
        let _ = CloseHandle(impersonation);
        result.map_err(|status| format!("registering as the worker: {status:#010x}"))
    }
}

/// The SID a VM's worker runs as: `S-1-5-83-1-` and the GUID as four numbers.
fn vm_sid(vm: u128) -> String {
    let bytes = GUID::from_u128(vm);
    let raw: [u32; 4] = unsafe { std::mem::transmute(bytes) };
    format!("S-1-5-83-1-{}-{}-{}-{}", raw[0], raw[1], raw[2], raw[3])
}

fn enable_privilege(name: windows::core::PCWSTR) {
    // SAFETY: adjusts this process's own token.
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token).is_err() {
            return;
        }
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, name, &mut luid).is_ok() {
            let mut privileges = TOKEN_PRIVILEGES { PrivilegeCount: 1, ..Default::default() };
            privileges.Privileges[0].Luid = luid;
            privileges.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
            let _ = AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None);
        }
        let _ = CloseHandle(token);
    }
}

/// Runs `work` while impersonating SYSTEM, by winlogon.exe's token.
fn with_system<T>(work: impl FnOnce() -> Option<T>) -> Option<T> {
    let winlogon = processes().into_iter().find(|(name, _)| name.eq_ignore_ascii_case("winlogon.exe"))?;
    let token = open_token(winlogon.1, TOKEN_DUPLICATE | TOKEN_QUERY)?;
    // SAFETY: impersonation of a duplicated token, reverted before returning.
    unsafe {
        let mut system = HANDLE::default();
        let duplicated = DuplicateTokenEx(
            token,
            TOKEN_IMPERSONATE | TOKEN_QUERY,
            None,
            SecurityImpersonation,
            TokenImpersonation,
            &mut system,
        );
        let _ = CloseHandle(token);
        duplicated.ok()?;
        let impersonating = SetThreadToken(None, Some(system)).is_ok();
        let result = if impersonating { work() } else { None };
        let _ = RevertToSelf();
        let _ = CloseHandle(system);
        result
    }
}

/// The token of the vmwp.exe that runs as `sid`, opened to be duplicated.
fn find_worker(sid: &str) -> Option<HANDLE> {
    for (name, pid) in processes() {
        if !name.eq_ignore_ascii_case("vmwp.exe") {
            continue;
        }
        let Some(token) = open_token(pid, TOKEN_QUERY | TOKEN_DUPLICATE) else { continue };
        if token_sid(token).as_deref() == Some(sid) {
            return Some(token);
        }
        // SAFETY: a handle this opened.
        let _ = unsafe { CloseHandle(token) };
    }
    None
}

fn processes() -> Vec<(String, u32)> {
    let mut found = Vec::new();
    // SAFETY: a process snapshot walked and closed here.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return found };
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            found.push((String::from_utf16_lossy(&entry.szExeFile[..length]), entry.th32ProcessID));
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    found
}

fn open_token(pid: u32, access: windows::Win32::Security::TOKEN_ACCESS_MASK) -> Option<HANDLE> {
    // SAFETY: opens a process and its token; the process handle is closed here.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, access, &mut token);
        let _ = CloseHandle(process);
        opened.ok().map(|_| token)
    }
}

fn token_sid(token: HANDLE) -> Option<String> {
    // SAFETY: reads the token's user into a buffer of the size it asks for.
    unsafe {
        let mut size = 0;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
        let mut buffer = vec![0u8; size as usize];
        GetTokenInformation(token, TokenUser, Some(buffer.as_mut_ptr().cast::<c_void>()), size, &mut size)
            .ok()?;
        let user = &*(buffer.as_ptr().cast::<TOKEN_USER>());
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).ok()?;
        let sid = text.to_string().ok();
        windows::Win32::Foundation::LocalFree(Some(windows::Win32::Foundation::HLOCAL(text.0.cast())));
        sid
    }
}

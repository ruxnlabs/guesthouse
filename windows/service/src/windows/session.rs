//! Starting a program in the signed-in user's session with the rights a guest's viewer needs and
//! no more (lab, `layer4.md`, "The viewer's rights in the product", measured):
//!
//! - An S4U logon (MSV1_0) for the console session's user, as the system may, with two groups
//!   added: `NT VIRTUAL MACHINE\Virtual Machines` (S-1-5-83-0), which registering as a VM's display
//!   process needs, and the session's logon SID, which the user's desktop lets in.
//! - Cut down as UAC cuts an administrator's (`LUA_TOKEN`), at medium integrity: a guest that
//!   breaks the viewer gets no more than the user's own apps have. Such a token can't connect to a
//!   VM's Hyper-V socket (10013), so the service connects and hands the sockets over.
//! - Started suspended, given what it needs on its standard input once its process ID is known,
//!   then let run. Its input stays open for more ([`Viewer::give`]) until the service lets go.

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, HLOCAL, LUID, LocalFree, NTSTATUS, SetHandleInformation,
    WAIT_OBJECT_0,
};
use windows::Win32::Security::Authentication::Identity::{
    LSA_STRING, LsaDeregisterLogonProcess, LsaFreeReturnBuffer, LsaLogonUser, LsaLookupAuthenticationPackage,
    LsaRegisterLogonProcess, MSV1_0_S4U_LOGON, MsV1_0S4ULogon, SECURITY_LOGON_TYPE,
};
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::{
    AllocateLocallyUniqueId, CreateRestrictedToken, GetLengthSid, GetTokenInformation, LUA_TOKEN,
    LookupAccountSidW, PSID, QUOTA_LIMITS, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SID_NAME_USE,
    SetTokenInformation, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_SOURCE,
    TOKEN_USER, TokenIntegrityLevel, TokenLogonSid, TokenSessionId, TokenUser,
};
use windows::Win32::Storage::FileSystem::WriteFile;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, ResumeThread,
    STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PSTR, PWSTR, w};

const SE_GROUP_MANDATORY: u32 = 0x1;
const SE_GROUP_ENABLED_BY_DEFAULT: u32 = 0x2;
const SE_GROUP_ENABLED: u32 = 0x4;
const SE_GROUP_INTEGRITY: u32 = 0x20;
const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;
const ALWAYS_ON: u32 = SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED;

/// TOKEN_GROUPS with room for the two added.
#[repr(C)]
struct TwoGroups {
    count: u32,
    groups: [SID_AND_ATTRIBUTES; 2],
}

/// A handle closed when it goes.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: a handle this owns.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// A SID Windows allocated, freed when it goes.
struct Sid(PSID);

impl Sid {
    fn parse(text: &str) -> Result<Self, String> {
        let mut sid = PSID::default();
        // SAFETY: Windows allocates the SID; freed on drop.
        unsafe { ConvertStringSidToSidW(&HSTRING::from(text), &mut sid) }
            .map_err(|error| format!("{text}: {error}"))?;
        Ok(Self(sid))
    }
}

impl Drop for Sid {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSidToSidW.
        let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

fn token_bytes(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u8>, String> {
    let mut size = 0;
    // SAFETY: asks the size, then fills a buffer of it.
    unsafe {
        let _ = GetTokenInformation(token, class, None, 0, &mut size);
        let mut buffer = vec![0u8; size as usize];
        GetTokenInformation(token, class, Some(buffer.as_mut_ptr().cast()), size, &mut size)
            .map_err(|error| format!("the user's token ({}): {error}", class.0))?;
        Ok(buffer)
    }
}

fn check(status: NTSTATUS, what: &str) -> Result<(), String> {
    if status.0 < 0 { Err(format!("{what}: {:#010x}", status.0 as u32)) } else { Ok(()) }
}

/// The signed-in user's token, from the console session.
fn session_user() -> Result<(u32, Owned), String> {
    // SAFETY: plain calls; the token is owned from here.
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        let mut token = HANDLE::default();
        WTSQueryUserToken(session, &mut token).map_err(|error| format!("nobody is signed in: {error}"))?;
        Ok((session, Owned(token)))
    }
}

/// The user's token for the viewer: S4U, the VM group and the session's logon SID added, cut down,
/// medium integrity, in `session`.
fn viewer_token(user_token: HANDLE, session: u32) -> Result<Owned, String> {
    // SAFETY: Windows calls in order, each checked; buffers live past the calls that use them.
    unsafe {
        let user = token_bytes(user_token, TokenUser)?;
        let user_sid = (*(user.as_ptr().cast::<TOKEN_USER>())).User.Sid;
        let (mut name, mut domain) = (vec![0u16; 256], vec![0u16; 256]);
        let (mut name_size, mut domain_size) = (256u32, 256u32);
        let mut kind = SID_NAME_USE::default();
        LookupAccountSidW(
            None,
            user_sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_size,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_size,
            &mut kind,
        )
        .map_err(|error| format!("the user's name: {error}"))?;
        name.truncate(name_size as usize);
        domain.truncate(domain_size as usize);
        let logon = token_bytes(user_token, TokenLogonSid)?;
        let logon_sid = (*(logon.as_ptr().cast::<TOKEN_GROUPS>())).Groups[0].Sid;

        let process_name = b"Guesthouse";
        let process = LSA_STRING {
            Length: process_name.len() as u16,
            MaximumLength: process_name.len() as u16,
            Buffer: PSTR(process_name.as_ptr().cast_mut()),
        };
        let mut lsa = HANDLE::default();
        let mut mode = 0u32;
        check(LsaRegisterLogonProcess(&process, &mut lsa, &mut mode), "registering with LSA")?;
        let result = (|| -> Result<Owned, String> {
            let package_name = b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0";
            let package_string = LSA_STRING {
                Length: package_name.len() as u16,
                MaximumLength: package_name.len() as u16,
                Buffer: PSTR(package_name.as_ptr().cast_mut()),
            };
            let mut package = 0u32;
            check(LsaLookupAuthenticationPackage(lsa, &package_string, &mut package), "the MSV1_0 package")?;
            let header = size_of::<MSV1_0_S4U_LOGON>();
            let mut submit = vec![0u8; header + (name.len() + domain.len()) * 2];
            let base = submit.as_mut_ptr();
            let name_at = base.add(header).cast::<u16>();
            std::ptr::copy_nonoverlapping(name.as_ptr(), name_at, name.len());
            let domain_at = name_at.add(name.len());
            std::ptr::copy_nonoverlapping(domain.as_ptr(), domain_at, domain.len());
            let logon_info = &mut *base.cast::<MSV1_0_S4U_LOGON>();
            logon_info.MessageType = MsV1_0S4ULogon;
            logon_info.UserPrincipalName.Length = (name.len() * 2) as u16;
            logon_info.UserPrincipalName.MaximumLength = (name.len() * 2) as u16;
            logon_info.UserPrincipalName.Buffer = PWSTR(name_at);
            logon_info.DomainName.Length = (domain.len() * 2) as u16;
            logon_info.DomainName.MaximumLength = (domain.len() * 2) as u16;
            logon_info.DomainName.Buffer = PWSTR(domain_at);

            let vm_group = Sid::parse("S-1-5-83-0")?;
            let groups = TwoGroups {
                count: 2,
                groups: [
                    SID_AND_ATTRIBUTES { Sid: vm_group.0, Attributes: ALWAYS_ON },
                    SID_AND_ATTRIBUTES { Sid: logon_sid, Attributes: ALWAYS_ON | SE_GROUP_LOGON_ID },
                ],
            };
            let mut source = TOKEN_SOURCE::default();
            for (to, from) in source.SourceName.iter_mut().zip(b"Ghouse\0\0") {
                *to = *from as _;
            }
            AllocateLocallyUniqueId(&mut source.SourceIdentifier).map_err(|error| error.to_string())?;
            let (mut profile, mut profile_size) = (std::ptr::null_mut::<c_void>(), 0u32);
            let mut logon_id = LUID::default();
            let mut token = HANDLE::default();
            let mut quotas = QUOTA_LIMITS::default();
            let mut sub = 0i32;
            let status = LsaLogonUser(
                lsa,
                &process,
                SECURITY_LOGON_TYPE::Network,
                package,
                submit.as_ptr().cast(),
                submit.len() as u32,
                Some((&raw const groups).cast::<TOKEN_GROUPS>()),
                &source,
                &mut profile,
                &mut profile_size,
                &mut logon_id,
                &mut token,
                &mut quotas,
                &mut sub,
            );
            if !profile.is_null() {
                let _ = LsaFreeReturnBuffer(profile);
            }
            check(status, &format!("the user's logon for the viewer (sub-status {:#010x})", sub as u32))?;
            Ok(Owned(token))
        })();
        let _ = LsaDeregisterLogonProcess(lsa);
        let full = result?;

        let mut cut = HANDLE::default();
        CreateRestrictedToken(full.0, LUA_TOKEN, None, None, None, &mut cut)
            .map_err(|error| format!("cutting the viewer's token down: {error}"))?;
        let cut = Owned(cut);
        let medium = Sid::parse("S-1-16-8192")?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES { Sid: medium.0, Attributes: SE_GROUP_INTEGRITY },
        };
        SetTokenInformation(
            cut.0,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            (size_of::<TOKEN_MANDATORY_LABEL>() + GetLengthSid(medium.0) as usize) as u32,
        )
        .map_err(|error| format!("the viewer's integrity: {error}"))?;
        SetTokenInformation(cut.0, TokenSessionId, (&raw const session).cast(), size_of::<u32>() as u32)
            .map_err(|error| format!("the viewer's session: {error}"))?;
        Ok(cut)
    }
}

/// A viewer the service started: its process, and its standard input, open for more.
pub struct Viewer {
    pub pid: u32,
    process: Owned,
    input: Owned,
}

// SAFETY: process and pipe handles may be used from any thread.
unsafe impl Send for Viewer {}

impl Viewer {
    /// Writes `bytes` to the viewer's standard input.
    pub fn give(&self, bytes: &[u8]) -> Result<(), String> {
        write_all(&self.input, bytes)
    }

    /// Waits up to `patience` for the viewer to end; true once it has.
    pub fn ended_within(&self, patience: std::time::Duration) -> bool {
        let millis = patience.as_millis().min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: waits on the process handle this owns.
        let waited = unsafe { WaitForSingleObject(self.process.0, millis) };
        waited == WAIT_OBJECT_0
    }
}

fn write_all(pipe: &Owned, bytes: &[u8]) -> Result<(), String> {
    let mut written = 0u32;
    // SAFETY: writes from a buffer that lives for the call to a pipe this owns.
    unsafe { WriteFile(pipe.0, Some(bytes), Some(&mut written), None) }.map_err(|error| error.to_string())?;
    if written as usize == bytes.len() { Ok(()) } else { Err("the viewer's input was cut short".into()) }
}

/// Starts `program` with `arguments` in the user's session as the viewer, and writes what
/// `input(process ID)` makes to its standard input before it runs.
pub fn start_viewer(
    program: &Path,
    arguments: &[&str],
    input: impl FnOnce(u32) -> Result<Vec<u8>, String>,
) -> Result<Viewer, String> {
    let (session, user_token) = session_user()?;
    let token = viewer_token(user_token.0, session)?;
    // SAFETY: a pipe whose read end only the child inherits; the child started suspended, given its
    // input, then let run, or ended if that fails; every handle closed.
    unsafe {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut read, &mut write, Some(&attributes), 0)
            .map_err(|error| format!("a pipe: {error}"))?;
        let (read, write) = (Owned(read), Owned(write));
        SetHandleInformation(write.0, HANDLE_FLAG_INHERIT.0, Default::default())
            .map_err(|error| error.to_string())?;

        let mut environment = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut environment, Some(user_token.0), false)
            .map_err(|error| error.to_string())?;
        let quoted = |part: &str| if part.contains(' ') { format!("\"{part}\"") } else { part.to_owned() };
        let mut line = quoted(&program.to_string_lossy());
        for argument in arguments {
            line.push(' ');
            line.push_str(&quoted(argument));
        }
        let mut command: Vec<u16> = line.encode_utf16().chain(std::iter::once(0)).collect();
        let desktop = w!("winsta0\\default");
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_ptr().cast_mut()),
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: read.0,
            ..Default::default()
        };
        let mut information = PROCESS_INFORMATION::default();
        let started = CreateProcessAsUserW(
            Some(token.0),
            &HSTRING::from(program.as_os_str()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            Some(environment),
            PCWSTR::null(),
            &startup,
            &mut information,
        );
        let _ = DestroyEnvironmentBlock(environment);
        started.map_err(|error| format!("starting {}: {error}", program.display()))?;
        let (process, thread) = (Owned(information.hProcess), Owned(information.hThread));
        drop(read);
        let given = input(information.dwProcessId).and_then(|bytes| write_all(&write, &bytes));
        if let Err(error) = given {
            let _ = TerminateProcess(process.0, 1);
            return Err(error);
        }
        ResumeThread(thread.0);
        Ok(Viewer { pid: information.dwProcessId, process, input: write })
    }
}

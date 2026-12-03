//! Tries the product's route for the viewer's rights, as the service would take it: run as SYSTEM,
//! it starts PROGRAM in the signed-in user's session, on their desktop, as that user plus the group
//! `NT VIRTUAL MACHINE\Virtual Machines` (S-1-5-83-0), which registering as a VM's display process
//! needs. The token comes from an S4U logon for the user with the group added; unless `--full`, it
//! is cut down as UAC cuts an administrator's (LUA) and set to medium integrity, so a guest that
//! breaks the viewer gets no more than the user has. The program's output goes to OUT.
//!
//! `session_launch [--full] OUT PROGRAM [ARGS...]`, as SYSTEM (a scheduled task as SYSTEM will do);
//! `GH_INTEGRITY` set to an integrity SID cuts it down at that level instead of medium.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    let mut arguments: Vec<String> = std::env::args().skip(1).collect();
    let full = arguments.first().is_some_and(|argument| argument == "--full");
    if full {
        arguments.remove(0);
    }
    // Also `Hyper-V Administrators` (S-1-5-32-578), which Hyper-V lets at a VM's sockets.
    let hyper_v = arguments.first().is_some_and(|argument| argument == "--hyper-v-admins");
    if hyper_v {
        arguments.remove(0);
    }
    if arguments.len() < 2 {
        eprintln!("usage: session_launch [--full] OUT PROGRAM [ARGS...]");
        return std::process::ExitCode::FAILURE;
    }
    match launch::run(&arguments[0], &arguments[1..], full, hyper_v) {
        Ok(said) => {
            println!("{said}");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            println!("failed: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
mod launch {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LUID, LocalFree, NTSTATUS};
    use windows::Win32::Security::Authentication::Identity::{
        LSA_STRING, LsaDeregisterLogonProcess, LsaFreeReturnBuffer, LsaLogonUser,
        LsaLookupAuthenticationPackage, LsaRegisterLogonProcess, MSV1_0_S4U_LOGON, MsV1_0S4ULogon,
        SECURITY_LOGON_TYPE,
    };
    use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
    use windows::Win32::Security::{
        AllocateLocallyUniqueId, CreateRestrictedToken, DuplicateTokenEx, GetTokenInformation, LUA_TOKEN,
        LookupAccountSidW, PSID, QUOTA_LIMITS, SECURITY_ATTRIBUTES, SID_AND_ATTRIBUTES, SID_NAME_USE,
        SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_GROUPS, TOKEN_MANDATORY_LABEL,
        TOKEN_SOURCE, TOKEN_USER, TokenIntegrityLevel, TokenLogonSid, TokenPrimary, TokenSessionId,
        TokenUser,
    };
    use windows::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, STARTF_USESTDHANDLES,
        STARTUPINFOW,
    };
    use windows::core::{HSTRING, PCWSTR, PWSTR, w};

    const SE_GROUP_MANDATORY: u32 = 0x1;
    const SE_GROUP_ENABLED_BY_DEFAULT: u32 = 0x2;
    const SE_GROUP_ENABLED: u32 = 0x4;
    const SE_GROUP_INTEGRITY: u32 = 0x20;
    const SE_GROUP_LOGON_ID: u32 = 0xC000_0000;

    /// TOKEN_GROUPS with room for three.
    #[repr(C)]
    struct Groups {
        count: u32,
        groups: [SID_AND_ATTRIBUTES; 3],
    }

    fn check(status: NTSTATUS, what: &str) -> Result<(), String> {
        if status.0 < 0 { Err(format!("{what}: {:#010x}", status.0 as u32)) } else { Ok(()) }
    }

    fn token_bytes(
        token: HANDLE,
        class: windows::Win32::Security::TOKEN_INFORMATION_CLASS,
    ) -> Result<Vec<u8>, String> {
        let mut size = 0;
        // SAFETY: asks the size, then fills a buffer of it.
        unsafe {
            let _ = GetTokenInformation(token, class, None, 0, &mut size);
            let mut buffer = vec![0u8; size as usize];
            GetTokenInformation(token, class, Some(buffer.as_mut_ptr().cast()), size, &mut size)
                .map_err(|error| format!("token information {}: {error}", class.0))?;
            Ok(buffer)
        }
    }

    fn sid(text: &str) -> Result<PSID, String> {
        let mut sid = PSID::default();
        // SAFETY: Windows allocates the SID; it is freed with LocalFree by the caller.
        unsafe { ConvertStringSidToSidW(&HSTRING::from(text), &mut sid) }
            .map_err(|error| format!("{text}: {error}"))?;
        Ok(sid)
    }

    pub fn run(out: &str, program: &[String], full: bool, hyper_v: bool) -> Result<String, String> {
        // SAFETY: Windows calls in order, each checked; handles closed and buffers freed at the end.
        unsafe {
            let session = WTSGetActiveConsoleSessionId();
            let mut user_token = HANDLE::default();
            WTSQueryUserToken(session, &mut user_token)
                .map_err(|error| format!("the session's user: {error}"))?;

            // Who the user is, and the logon SID their desktop lets in.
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

            // An S4U logon for the user, with the VM group and the session's logon SID added.
            let mut lsa = HANDLE::default();
            let mut mode = 0u32;
            let process_name = b"Guesthouse";
            let process = LSA_STRING {
                Length: process_name.len() as u16,
                MaximumLength: process_name.len() as u16,
                Buffer: windows::core::PSTR(process_name.as_ptr().cast_mut()),
            };
            check(LsaRegisterLogonProcess(&process, &mut lsa, &mut mode), "registering with LSA")?;
            let package_name = b"MICROSOFT_AUTHENTICATION_PACKAGE_V1_0";
            let package_string = LSA_STRING {
                Length: package_name.len() as u16,
                MaximumLength: package_name.len() as u16,
                Buffer: windows::core::PSTR(package_name.as_ptr().cast_mut()),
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

            let vm_group = sid("S-1-5-83-0")?;
            let hyper_v_admins = sid("S-1-5-32-578")?;
            let groups = Groups {
                count: if hyper_v { 3 } else { 2 },
                groups: [
                    SID_AND_ATTRIBUTES {
                        Sid: vm_group,
                        Attributes: SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED,
                    },
                    SID_AND_ATTRIBUTES {
                        Sid: logon_sid,
                        Attributes: SE_GROUP_MANDATORY
                            | SE_GROUP_ENABLED_BY_DEFAULT
                            | SE_GROUP_ENABLED
                            | SE_GROUP_LOGON_ID,
                    },
                    SID_AND_ATTRIBUTES {
                        Sid: hyper_v_admins,
                        Attributes: SE_GROUP_MANDATORY | SE_GROUP_ENABLED_BY_DEFAULT | SE_GROUP_ENABLED,
                    },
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
            let _ = LsaDeregisterLogonProcess(lsa);
            check(status, &format!("the S4U logon (sub-status {:#010x})", sub as u32))?;

            // Cut down as UAC would, at medium integrity, unless asked not to.
            let mut primary = HANDLE::default();
            if full {
                DuplicateTokenEx(
                    token,
                    TOKEN_ALL_ACCESS,
                    None,
                    SecurityImpersonation,
                    TokenPrimary,
                    &mut primary,
                )
                .map_err(|error| error.to_string())?;
            } else {
                CreateRestrictedToken(token, LUA_TOKEN, None, None, None, &mut primary)
                    .map_err(|error| format!("cutting the token down: {error}"))?;
                // GH_INTEGRITY picks another level, for trying which one a path needs (S-1-16-12288 is high).
                let level = std::env::var("GH_INTEGRITY").unwrap_or_else(|_| "S-1-16-8192".to_owned());
                let medium = sid(&level)?;
                let label = TOKEN_MANDATORY_LABEL {
                    Label: SID_AND_ATTRIBUTES { Sid: medium, Attributes: SE_GROUP_INTEGRITY },
                };
                SetTokenInformation(
                    primary,
                    TokenIntegrityLevel,
                    (&raw const label).cast(),
                    (size_of::<TOKEN_MANDATORY_LABEL>()
                        + windows::Win32::Security::GetLengthSid(medium) as usize) as u32,
                )
                .map_err(|error| format!("medium integrity: {error}"))?;
                let _ = LocalFree(Some(HLOCAL(medium.0)));
            }
            let _ = CloseHandle(token);
            SetTokenInformation(
                primary,
                TokenSessionId,
                (&raw const session).cast(),
                size_of::<u32>() as u32,
            )
            .map_err(|error| format!("the session: {error}"))?;

            // The program on the user's desktop, its output to OUT.
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: std::ptr::null_mut(),
                bInheritHandle: true.into(),
            };
            let output = CreateFileW(
                &HSTRING::from(out),
                FILE_GENERIC_WRITE.0,
                FILE_SHARE_READ,
                Some(&attributes),
                CREATE_ALWAYS,
                FILE_ATTRIBUTE_NORMAL,
                None,
            )
            .map_err(|error| format!("{out}: {error}"))?;
            let mut environment = std::ptr::null_mut();
            CreateEnvironmentBlock(&mut environment, Some(user_token), false)
                .map_err(|error| error.to_string())?;
            let mut command: Vec<u16> = program
                .iter()
                .map(|part| if part.contains(' ') { format!("\"{part}\"") } else { part.clone() })
                .collect::<Vec<_>>()
                .join(" ")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let desktop = w!("winsta0\\default");
            let startup = STARTUPINFOW {
                cb: size_of::<STARTUPINFOW>() as u32,
                lpDesktop: PWSTR(desktop.as_ptr().cast_mut()),
                dwFlags: STARTF_USESTDHANDLES,
                hStdOutput: output,
                hStdError: output,
                ..Default::default()
            };
            let mut information = PROCESS_INFORMATION::default();
            let started = CreateProcessAsUserW(
                Some(primary),
                PCWSTR::null(),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                true,
                CREATE_UNICODE_ENVIRONMENT,
                Some(environment),
                PCWSTR::null(),
                &startup,
                &mut information,
            );
            let _ = DestroyEnvironmentBlock(environment);
            let _ = CloseHandle(output);
            let _ = LocalFree(Some(HLOCAL(vm_group.0)));
            let _ = LocalFree(Some(HLOCAL(hyper_v_admins.0)));
            let _ = CloseHandle(user_token);
            let _ = CloseHandle(primary);
            started.map_err(|error| format!("starting the program: {error}"))?;
            let _ = CloseHandle(information.hThread);
            let _ = CloseHandle(information.hProcess);
            Ok(format!(
                "started process {} in session {session} as {}\\{}{}{}",
                information.dwProcessId,
                String::from_utf16_lossy(&domain),
                String::from_utf16_lossy(&name),
                if full { " (full token)" } else { " (cut down, medium integrity)" },
                if hyper_v { " with Hyper-V Administrators" } else { "" }
            ))
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("session_launch runs on a Windows host");
}

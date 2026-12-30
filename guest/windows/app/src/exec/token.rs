//! Whom a command runs as: whoever is signed in to the desktop, with admin rights only if the host asked
//! for them and the user has them. It is never SYSTEM, which the agent itself runs as, and never in
//! session 0. Where Windows doesn't split an administrator's rights, a plain command has them all, as every
//! program of that user does. A copy runs without admin rights in any case, or not at all, and so does a
//! command that the host asks for as unprivileged.

use super::command::{AdminToken, Rights, Wanted, admin_token, desktop_session, unprivileged, wanted};
use super::job::done;
use crate::broker::windows::sys::Owned;
use crate::broker::windows::who::{Token, console, sessions};
use guesthouse_guest_exec::{ExecError, ExecOpen};
use std::io;
use windows_sys::Win32::Foundation::{
    ERROR_CTX_WINSTATION_NOT_FOUND, ERROR_FILE_NOT_FOUND, ERROR_NO_TOKEN, HANDLE,
};
use windows_sys::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, SetTokenInformation, TOKEN_ADJUST_DEFAULT,
    TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
    TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TokenElevation, TokenElevationType,
    TokenLinkedToken, TokenPrimary, TokenSessionId,
};

const NOBODY: &str = "nobody is signed in to a desktop session";
const NOT_ELEVATED: &str = "the signed-in user does not have an elevated token";
const NOT_STANDARD: &str = "file copy requires a non-elevated desktop user token";
const ONLY_ADMIN: &str = "the command may not have administrator rights, and Windows has no token without them \
     for the signed-in user, as with UAC off or for the built-in Administrator";
const BOTH: &str = "the command was asked for both with and without administrator rights";

/// Why nothing was started.
#[derive(Debug, PartialEq, Eq)]
pub struct Refusal {
    pub error: ExecError,
    pub message: String,
}

impl Refusal {
    pub fn start_failed(message: impl Into<String>) -> Self {
        Self { error: ExecError::StartFailed, message: message.into() }
    }

    /// Windows' own reason after what was tried.
    pub fn from_windows(what: &str, error: &io::Error) -> Self {
        Self::start_failed(format!("{what}: {error}"))
    }
}

pub struct User {
    pub session: u32,
    /// The user's SID.
    pub account: String,
    /// A token of the command's own to start its process with.
    pub token: Token,
}

/// The user at the desktop for a command, with the rights that it was asked for with.
pub fn command_user(open: &ExecOpen) -> Result<User, Refusal> {
    let denied = |why: &str| Refusal { error: ExecError::PermissionDenied, message: why.to_owned() };
    match wanted(open).ok_or_else(|| denied(BOTH))? {
        Wanted::Usual => desktop_user(false),
        Wanted::Admin => desktop_user(true),
        Wanted::Unprivileged => without_admin_rights(|| denied(ONLY_ADMIN)),
    }
}

/// The user at the desktop.
fn desktop_user(admin: bool) -> Result<User, Refusal> {
    let (session, user) = signed_in()?;
    let account = account_of(&user)?;
    let token = if admin { elevated(&user, &account, session)? } else { primary(&user, session)? };
    Ok(User { session, account, token })
}

/// The user at the desktop for a copy, with a token that Windows says has no admin rights. There is no
/// second best: without one, nothing is copied.
pub fn desktop_user_unprivileged() -> Result<User, Refusal> {
    without_admin_rights(|| Refusal::start_failed(NOT_STANDARD))
}

/// `none` is what to say if there is no such token.
fn without_admin_rights(none: impl FnOnce() -> Refusal) -> Result<User, Refusal> {
    let (session, user) = signed_in()?;
    let taken = unprivileged(user, |token| rights(token).ok(), |user| linked(user).ok());
    let (token, account) = taken.ok_or_else(none)?;
    Ok(User { session, account, token: primary(&token, session)? })
}

fn rights(token: &Token) -> io::Result<Rights> {
    Ok(Rights {
        account: token.account()?,
        elevation: about::<TOKEN_ELEVATION_TYPE>(token, TokenElevationType)?,
        is_elevated: is_elevated(token)?,
    })
}

/// The desktop's session, and the token of whoever is signed in to it, as Windows has it.
fn signed_in() -> Result<(u32, Token), Refusal> {
    let nobody = || Refusal { error: ExecError::NoDesktopSession, message: NOBODY.to_owned() };
    let session = desktop_session(sessions(), console()).ok_or_else(nobody)?;
    // They can sign out between the two calls.
    let user =
        Token::of_session(session).map_err(|error| match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_NO_TOKEN | ERROR_FILE_NOT_FOUND | ERROR_CTX_WINSTATION_NOT_FOUND) => nobody(),
            _ => Refusal::from_windows("Windows didn't say who is signed in", &error),
        })?;
    Ok((session, user))
}

fn account_of(token: &Token) -> Result<String, Refusal> {
    token.account().map_err(|error| Refusal::from_windows("Windows didn't say whose session it is", &error))
}

/// A token with admin rights, made of the user's own or of the one beside it.
fn elevated(user: &Token, account: &str, session: u32) -> Result<Token, Refusal> {
    let not_known = |error| Refusal::from_windows("Windows didn't say which rights the user has", &error);
    let kind = about::<TOKEN_ELEVATION_TYPE>(user, TokenElevationType).map_err(not_known)?;
    let beside;
    let source = match admin_token(kind, is_elevated(user).map_err(not_known)?) {
        Some(AdminToken::Own) => user,
        Some(AdminToken::Linked) => {
            beside = linked(user).map_err(|_| Refusal::start_failed(NOT_ELEVATED))?;
            &beside
        }
        None => return Err(Refusal::start_failed(NOT_ELEVATED)),
    };
    if !is_elevated(source).map_err(not_known)? || account_of(source)? != account {
        return Err(Refusal::start_failed(NOT_ELEVATED));
    }
    primary(source, session)
}

/// The token Windows keeps beside a user's own. Only a process that may act as part of Windows, as
/// SYSTEM's may, is given one that a process can be started with.
fn linked(user: &Token) -> io::Result<Token> {
    let linked = about::<TOKEN_LINKED_TOKEN>(user, TokenLinkedToken)?;
    Owned::new(linked.LinkedToken).map(Token::from_owned)
}

fn is_elevated(token: &Token) -> io::Result<bool> {
    about::<TOKEN_ELEVATION>(token, TokenElevation).map(|about| about.TokenIsElevated != 0)
}

/// One of the pieces of information about a token that are plain data.
trait About: Copy {}
impl About for TOKEN_ELEVATION {}
impl About for TOKEN_ELEVATION_TYPE {}
impl About for TOKEN_LINKED_TOKEN {}

fn about<T: About>(token: &Token, what: TOKEN_INFORMATION_CLASS) -> io::Result<T> {
    let mut value = std::mem::MaybeUninit::<T>::zeroed();
    let mut size = 0_u32;
    // SAFETY: `token` is open, `value` is aligned and sized to `size_of::<T>()` as Windows
    // requires for fixed-size token information classes, and `T` is plain data initialized by the call.
    done(unsafe {
        GetTokenInformation(token.raw(), what, value.as_mut_ptr().cast(), size_of::<T>() as u32, &mut size)
    })?;
    if size as usize != size_of::<T>() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Windows returned an unexpected token information size",
        ));
    }
    // SAFETY: `GetTokenInformation` succeeded and wrote `size_of::<T>()` bytes of plain data `T`.
    Ok(unsafe { value.assume_init() })
}

/// A primary token for a process in the session. The user's other token could be of another one.
fn primary(token: &Token, session: u32) -> Result<Token, Refusal> {
    let made = duplicate(token).and_then(|token| {
        // SAFETY: the token is open and this process's own copy, and the number outlives the call.
        done(unsafe {
            SetTokenInformation(
                token.raw(),
                TokenSessionId,
                (&raw const session).cast(),
                size_of_val(&session) as u32,
            )
        })?;
        Ok(token)
    });
    made.map_err(|error| Refusal::from_windows("Windows gave no token for a process of the user's", &error))
}

fn duplicate(token: &Token) -> io::Result<Token> {
    const RIGHTS: u32 =
        TOKEN_ASSIGN_PRIMARY | TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
    let mut copy: HANDLE = std::ptr::null_mut();
    // SAFETY: the token is open, no process inherits the copy, and its handle is written during the call.
    done(unsafe {
        DuplicateTokenEx(
            token.raw(),
            RIGHTS,
            std::ptr::null(),
            SecurityImpersonation,
            TokenPrimary,
            &mut copy,
        )
    })?;
    Owned::new(copy).map(Token::from_owned)
}

//! What to start for an OPEN: the program's file, its command line, its folder and its environment. All
//! of it is text, so it is tested on any system.

use crate::broker::{SYSTEM_SID, SessionEntry, target};
use guesthouse_guest_exec::windows_cmd::{BATCH_HINT, DEFAULT_PATHEXT, ProgramError};
use guesthouse_guest_exec::{ExecError, ExecOpen};

/// What a private pipe's name starts with, before 32 hexadecimal digits that nobody can guess.
const PIPE_PREFIX: &str = "guesthouse-exec-";
const NONCE_DIGITS: usize = 32;

pub fn pipe_name(nonce: &str) -> String {
    format!("{PIPE_PREFIX}{nonce}")
}

/// Whether this is a name the agent gives. A worker connects to no other.
pub fn is_pipe_name(name: &str) -> bool {
    name.strip_prefix(PIPE_PREFIX).is_some_and(|nonce| {
        nonce.len() == NONCE_DIGITS && nonce.bytes().all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The session a command runs in: the one at the console if somebody is signed in to it, and otherwise
/// the one the session broker takes. Never session 0, which has no desktop anybody sees and where a
/// command would be among the services.
pub fn desktop_session(mut entries: Vec<SessionEntry>, console: i32) -> Option<u32> {
    entries.retain(|entry| entry.id > 0);
    u32::try_from(target("console", &entries, console)).ok().filter(|&session| session != 0)
}

/// What a process ends with that Windows made while its session is being signed out of, as at the start of a
/// restart (`STATUS_DLL_INIT_FAILED_LOGOFF`). Windows ends it before its first instruction.
const SIGNED_OUT: u32 = 0xC000_026B;

/// Why a worker that never connected did nothing of what it was for, by what its process ended with, if it did.
/// `whose` is what it was for. A session that is being signed out of is as good as none, though Windows still
/// calls it active: whoever waits for a session has to hear that there may be another.
pub fn not_connected(whose: &str, ended_with: Option<u32>) -> (ExecError, String) {
    if ended_with == Some(SIGNED_OUT) {
        return (ExecError::NoDesktopSession, "the desktop session is being signed out of".to_owned());
    }
    (ExecError::StartFailed, format!("the {whose}'s worker didn't connect to the agent"))
}

/// The kinds of a `TOKEN_ELEVATION_TYPE`: the usual one, and two for a user whose rights Windows split, which
/// are the token with all of them and the one without.
const DEFAULT: i32 = 1;
const FULL: i32 = 2;
const LIMITED: i32 = 3;

/// Which token a command with admin rights takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminToken {
    /// The user's own has them.
    Own,
    /// The one Windows keeps beside it, for when the user says yes to its question.
    Linked,
}

/// `elevation` is a `TOKEN_ELEVATION_TYPE`. A user who is no administrator has no token for this, and
/// SYSTEM's is never taken in its place.
pub fn admin_token(elevation: i32, is_elevated: bool) -> Option<AdminToken> {
    match elevation {
        FULL => Some(AdminToken::Own),
        LIMITED => Some(AdminToken::Linked),
        DEFAULT if is_elevated => Some(AdminToken::Own),
        _ => None,
    }
}

/// Which rights a command is to have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    /// Those that the user's programs have, whichever these are.
    Usual,
    Admin,
    /// The user's without admin rights, as a copy has them, or it isn't started.
    Unprivileged,
}

/// `None` if it was asked for with admin rights and without them.
pub fn wanted(open: &ExecOpen) -> Option<Wanted> {
    match (open.admin, open.unprivileged) {
        (false, false) => Some(Wanted::Usual),
        (true, false) => Some(Wanted::Admin),
        (false, true) => Some(Wanted::Unprivileged),
        (true, true) => None,
    }
}

/// Which token a copy takes, which never has admin rights, and a command that may not have them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StandardToken {
    /// The user's own has none.
    Own,
    /// The one Windows keeps beside it, as the user's own is the one with them.
    Linked,
}

/// `elevation` is a `TOKEN_ELEVATION_TYPE`. Where Windows doesn't split the rights, as for its built-in
/// administrator or with its questions turned off, an elevated user has no token without them. Nor is there
/// one where the two answers don't go together, or where the kind is one that isn't known here.
pub fn standard_token(elevation: i32, is_elevated: bool) -> Option<StandardToken> {
    match (elevation, is_elevated) {
        (DEFAULT | LIMITED, false) => Some(StandardToken::Own),
        (FULL, true) => Some(StandardToken::Linked),
        _ => None,
    }
}

/// What Windows says of a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rights {
    /// The user's SID.
    pub account: String,
    pub elevation: i32,
    pub is_elevated: bool,
}

/// The token for a copy or an unprivileged command, and whose it is: the user's `own` or the one that `linked` finds beside it, once
/// `look` says that it is without admin rights. The one beside it has to be of the kind that Windows took them
/// from, and the same user's. `None` if there is no such token, or if Windows doesn't say so: nothing is
/// tried with more rights than it should have. It is never SYSTEM's.
pub fn unprivileged<T>(
    own: T,
    look: impl Fn(&T) -> Option<Rights>,
    linked: impl FnOnce(&T) -> Option<T>,
) -> Option<(T, String)> {
    let Rights { account, elevation, is_elevated } = look(&own)?;
    if account == SYSTEM_SID {
        return None;
    }
    let token = match standard_token(elevation, is_elevated)? {
        StandardToken::Own => own,
        StandardToken::Linked => {
            let beside = linked(&own)?;
            let is_without = |beside: &Rights| {
                beside.elevation == LIMITED && !beside.is_elevated && beside.account == account
            };
            look(&beside).filter(is_without)?;
            beside
        }
    };
    Some((token, account))
}

/// Whether a process of a command is the one Windows starts for a console. A lone one of those can
/// outlive the program by a moment, and is nothing that the program left behind. It is only taken for one
/// if it is Windows' own file, as any program can have its name.
pub fn is_console_host(image: &str, system_folder: &str) -> bool {
    let own = format!("{}\\conhost.exe", system_folder.trim_end_matches('\\'));
    image.eq_ignore_ascii_case(&own)
}

/// Names and values in UTF-16, as Windows has them, whatever they hold.
pub type Environment = Vec<(Vec<u16>, Vec<u16>)>;

/// The user's variables with the command's own on top. Windows takes a name in any case for the same.
pub fn merged_environment(own: Environment, more: &[(String, String)]) -> Result<Environment, String> {
    let mut merged = own;
    for (name, value) in more {
        if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
            return Err("the command's environment has a name or a value that can't be set".to_owned());
        }
        let name: Vec<u16> = name.encode_utf16().collect();
        let folded = folded(&name);
        merged.retain(|(other, _)| self::folded(other) != folded);
        merged.push((name, value.encode_utf16().collect()));
    }
    // Windows wants them in this order.
    merged.sort_by_cached_key(|(name, _)| self::folded(name));
    Ok(merged)
}

/// A name with capital letters, one for one, as Windows compares them.
fn folded(name: &[u16]) -> Vec<u16> {
    let mut folded = Vec::with_capacity(name.len());
    for letter in char::decode_utf16(name.iter().copied()) {
        match letter {
            Ok(letter) => {
                let mut capital = letter.to_uppercase();
                let capital = capital.next().filter(|_| capital.next().is_none()).unwrap_or(letter);
                folded.extend_from_slice(capital.encode_utf16(&mut [0; 2]));
            }
            Err(alone) => folded.push(alone.unpaired_surrogate()),
        }
    }
    folded
}

/// The value of a variable, unless it isn't there or empty.
pub fn variable(environment: &Environment, name: &str) -> Option<String> {
    let wanted = folded(&name.encode_utf16().collect::<Vec<_>>());
    let (_, value) = environment.iter().find(|(name, _)| folded(name) == wanted)?;
    (!value.is_empty()).then(|| String::from_utf16_lossy(value))
}

/// The environment as a new process takes it: each `NAME=VALUE` with a zero, and one more at the end.
pub fn environment_block(environment: &Environment) -> Vec<u16> {
    let mut block = Vec::new();
    for (name, value) in environment {
        block.extend_from_slice(name);
        block.push(u16::from(b'='));
        block.extend_from_slice(value);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// The endings of programs, in the order they are tried.
pub fn path_ext(environment: &Environment) -> String {
    variable(environment, "PATHEXT").unwrap_or_else(|| DEFAULT_PATHEXT.to_owned())
}

/// What the host is told of a program that isn't started. It names neither the program nor its folder, as
/// both can hold what is nobody else's business, and a message ends up in logs.
pub fn program_message(error: &ProgramError) -> &'static str {
    match error {
        ProgramError::NotFound { .. } => "program not found",
        ProgramError::Batch => BATCH_HINT,
    }
}

/// Where a program without a folder is looked for: the folders of `PATH`, then Windows' own if it isn't
/// one of them, then the command's folder if the host named one. That comes last, so a file in it can't
/// take the place of a program of the system.
///
/// What isn't a whole path is left out, as it would mean another folder from one moment to the next.
pub fn search_folders(environment: &Environment, system: &str, folder: Option<&str>) -> Vec<String> {
    let path = variable(environment, "PATH").unwrap_or_default();
    let of_path = path.split(';').map(|folder| folder.trim().trim_matches('"'));
    let folders = of_path.chain([system]).chain(folder);
    folders.filter(|folder| is_whole_path(folder)).map(str::to_owned).collect()
}

/// The folder a command starts in, as the host named it: from the user's own one if it isn't whole.
pub fn start_folder(home: &str, folder: &str) -> String {
    if folder.contains(['\\', '/', ':']) {
        from_folder(home, folder)
    } else {
        from_folder(home, &format!(".\\{folder}"))
    }
}

/// Whether it starts at a drive or a share.
fn is_whole_path(path: &str) -> bool {
    let is_separator = |byte: &u8| matches!(byte, b'\\' | b'/');
    match path.as_bytes() {
        [drive, b':', separator, ..] => drive.is_ascii_alphabetic() && is_separator(separator),
        [first, second, ..] => is_separator(first) && is_separator(second),
        _ => false,
    }
}

/// A path as it is meant from a folder. A name without any folder in it stays one, as that is looked for.
pub fn from_folder(folder: &str, path: &str) -> String {
    let folder = folder.trim_end_matches(['\\', '/']);
    if is_whole_path(path) || !path.contains(['\\', '/']) || path.contains(':') {
        path.to_owned()
    } else if path.starts_with(['\\', '/']) {
        // From the top of the folder's drive.
        let drive = folder.get(..2).filter(|drive| drive.ends_with(':')).unwrap_or(folder);
        format!("{drive}{path}")
    } else {
        format!("{folder}\\{path}")
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;

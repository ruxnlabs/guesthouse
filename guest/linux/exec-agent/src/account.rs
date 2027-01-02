//! Who a command runs as.
//!
//! The agent runs as root in a guest, and a command only does if it was asked for with admin rights.
//! Every other runs as the guest's own user. If that user can't be found, the command isn't run: it
//! never falls back to root. An agent that isn't root itself, as in a test on a developer's machine,
//! can't become anyone else, so it runs commands as its own user, and refuses where another is named.

use crate::sys::{self, User};
use std::ffi::OsString;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

/// Written when the guest is installed, with a line `user=NAME`.
pub const ACCOUNT_FILE: &str = "/etc/nvfwd/account.conf";
/// Written by the Mac host's Linux installers, with the guest username on line 1.
pub const MAC_ACCOUNT_FILE: &str = "/etc/guesthouse/desktop-user";
/// What the user of a guest from before that file is called.
const FALLBACK_USER: &str = "desk";
const ROOT_UID: u32 = 0;
const MOST_NAME_CHARS: usize = 32;
/// Much more than the file ever has.
const MOST_ACCOUNT_FILE_BYTES: u64 = 4096;
const SEARCH_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Whom the child has to become, after it is in its cgroup and before its program starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
}

#[derive(Debug)]
pub struct Account {
    user: User,
    /// `None` if the agent runs as this user already.
    pub change_to: Option<Identity>,
}

impl Account {
    pub fn uid(&self) -> u32 {
        self.user.uid
    }

    pub fn gid(&self) -> u32 {
        self.user.gid
    }

    /// To say in a message.
    pub fn name(&self) -> String {
        self.user.name.display().to_string()
    }

    /// All that a command finds in its environment, apart from what its OPEN adds. The agent's own is
    /// that of a system service, which is no use to a person's command.
    pub fn environment(&self) -> [(&'static str, OsString); 5] {
        let User { name, home, shell, .. } = &self.user;
        [
            ("HOME", home.clone()),
            ("USER", name.clone()),
            ("LOGNAME", name.clone()),
            ("SHELL", shell.clone()),
            ("PATH", SEARCH_PATH.into()),
        ]
    }
}

/// Why there is no account to run something as.
#[derive(Debug, PartialEq, Eq)]
pub enum NoAccount {
    /// The one there is has root's number.
    IsRoot(String),
    Other(String),
}

impl fmt::Display for NoAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::IsRoot(why) | Self::Other(why)) = self;
        f.write_str(why)
    }
}

impl From<String> for NoAccount {
    fn from(why: String) -> Self {
        Self::Other(why)
    }
}

impl From<NoAccount> for String {
    fn from(why: NoAccount) -> Self {
        why.to_string()
    }
}

/// Letters, digits, dots, dashes and underscores, and no name that is a number or an option. The
/// app's rule for a new account is stricter, but a guest that was installed by hand has any name.
pub fn is_user_name(name: &str) -> bool {
    let starts_well = name.starts_with(|first: char| first.is_ascii_alphabetic() || first == '_');
    let fits = |letter: char| letter.is_ascii_alphanumeric() || matches!(letter, '-' | '_' | '.');
    starts_well && name.len() <= MOST_NAME_CHARS && name.chars().all(fits) && name != "root"
}

/// The account for a command. `default_user` is the command line's, which counts before the file's.
pub fn find(admin: bool, default_user: Option<&str>, account_file: &Path) -> Result<Account, NoAccount> {
    let own_uid = sys::effective_uid();
    if admin {
        if own_uid != ROOT_UID {
            return Err("admin execution requires the agent to run as root".to_owned().into());
        }
        return Ok(Account { user: user_by_uid(ROOT_UID)?, change_to: None });
    }
    let named = match default_user {
        Some(name) => Some(name.to_owned()),
        None => match read_name(account_file)? {
            Some(name) => Some(name),
            None if account_file == Path::new(ACCOUNT_FILE) => {
                read_desktop_user(Path::new(MAC_ACCOUNT_FILE))?
            }
            None => None,
        },
    };
    if own_uid != ROOT_UID {
        return Ok(own_account(own_uid, named.as_deref())?);
    }
    let name = named.as_deref().unwrap_or(FALLBACK_USER);
    let user = user_by_name(name).map_err(|error| match named {
        Some(_) => error,
        None => format!("{} names no user to run commands as, and {error}", account_file.display()),
    })?;
    let groups = sys::groups_of(&user)
        .map_err(|error| format!("the groups of the user {name} can't be looked up: {error}"))?;
    let change_to = identity(&user, groups)?;
    Ok(Account { user, change_to: Some(change_to) })
}

/// For an agent without root's rights. Nobody named anyone if `named` is `None`, so its own user will do.
fn own_account(own_uid: u32, named: Option<&str>) -> Result<Account, String> {
    let user = user_by_uid(own_uid)?;
    if let Some(name) = named
        && user_by_name(name)?.uid != own_uid
    {
        return Err(format!("the agent has to run as root to run a command as {name}"));
    }
    Ok(Account { user, change_to: None })
}

/// The last thing between a wrong entry in the guest's user list and a command that runs as root.
fn identity(user: &User, groups: Vec<u32>) -> Result<Identity, NoAccount> {
    if user.uid == ROOT_UID {
        return Err(NoAccount::IsRoot(format!("the user {} is root by another name", user.name.display())));
    }
    Ok(Identity { uid: user.uid, gid: user.gid, groups })
}

fn user_by_name(name: &str) -> Result<User, String> {
    match sys::user_by_name(name) {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(format!("there is no user {name} in this guest")),
        Err(error) => Err(format!("the user {name} can't be looked up: {error}")),
    }
}

fn user_by_uid(uid: u32) -> Result<User, String> {
    match sys::user_by_uid(uid) {
        Ok(Some(user)) => Ok(user),
        Ok(None) => Err(format!("there is no user with the number {uid} in this guest")),
        Err(error) => Err(format!("the user with the number {uid} can't be looked up: {error}")),
    }
}

/// The name in the file, or `None` if there is no file or no name in it.
fn read_name(account_file: &Path) -> Result<Option<String>, String> {
    let unreadable = |error: io::Error| format!("{} can't be read: {error}", account_file.display());
    let file = match File::open(account_file) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    };
    let mut text = String::new();
    file.take(MOST_ACCOUNT_FILE_BYTES).read_to_string(&mut text).map_err(unreadable)?;
    let Some(name) = text.split('\n').find_map(|line| line.strip_prefix("user=")) else { return Ok(None) };
    match name {
        "" => Ok(None),
        name if is_user_name(name) => Ok(Some(name.to_owned())),
        _ => Err(format!("{} names no user this agent runs commands as", account_file.display())),
    }
}

/// The username on the first line of `/etc/guesthouse/desktop-user`, or `None` if absent or empty.
fn read_desktop_user(path: &Path) -> Result<Option<String>, String> {
    let unreadable = |error: io::Error| format!("{} can't be read: {error}", path.display());
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(unreadable(error)),
    };
    let mut text = String::new();
    file.take(MOST_ACCOUNT_FILE_BYTES).read_to_string(&mut text).map_err(unreadable)?;
    let line = text.lines().next().unwrap_or("").trim_end_matches('\r');
    match line {
        "" => Ok(None),
        name if is_user_name(name) => Ok(Some(name.to_owned())),
        _ => Err(format!("{} names no user this agent runs commands as", path.display())),
    }
}

#[cfg(test)]
#[path = "account_tests.rs"]
mod tests;

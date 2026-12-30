//! Where a copy reads or writes its one file.
//!
//! The path is walked one name at a time, each opened in the folder before it, and no link is followed,
//! neither on the way nor at the end. So there is no moment between a look and an open at which a folder
//! could be swapped for a link, and the file is where the path says or the copy is refused. A path that
//! doesn't start at the root starts at the user's home folder, which is the guest's own entry for the
//! user and is taken as it is.
//!
//! All of it is done by the copy's own process, with the user's rights.

use crate::sys::{self, Kind};
use guesthouse_guest_exec::CpFailureKind;
use std::ffi::{CStr, CString};
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

/// As long as Linux takes one in a single call, though here it is taken apart.
pub(crate) const MOST_PATH_BYTES: usize = 4096;
/// So much of a file may wait to get to the disk, as a copy can't be ended while it waits for that.
pub(crate) const SYNC_EVERY: u64 = 32 * 1024 * 1024;

/// Who may read, write and run a file, without the set-user, set-group and sticky bits.
pub(crate) const PERMISSION_BITS: u32 = 0o777;

/// Depth cap for recursive staging-directory removal, with room past `MAX_DIR_DEPTH`.
const MAX_REMOVE_DEPTH: usize = guesthouse_guest_exec::pax::MAX_DIR_DEPTH + 16;

const NO_FOLDERS: &str = "folder copy is not supported yet";

/// Which side of the copy it is, for the messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Destination,
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Destination => "destination",
        }
    }

    fn is_folder(self) -> Refusal {
        Refusal::new(format!("{} is a directory; {NO_FOLDERS}", self.name()))
    }
}

/// Why nothing was copied. The message never quotes the path, as messages end up in logs.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Refusal {
    pub message: String,
    /// The path as far as the link that wasn't followed, as it was given.
    pub skipped: Vec<String>,
    pub failure_kind: Option<CpFailureKind>,
}

impl Refusal {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into(), skipped: Vec::new(), failure_kind: None }
    }

    pub(crate) fn with_kind(mut self, kind: CpFailureKind) -> Self {
        self.failure_kind = Some(kind);
        self
    }

    pub(crate) fn link(what: &str, path: &str) -> Self {
        let message = format!("{what} is a symbolic link, and links are not followed");
        Self { message, skipped: vec![path.to_owned()], failure_kind: None }
    }
}

/// The names of a path, each with how far into the path it ends.
#[derive(Debug, PartialEq, Eq)]
struct Names<'a> {
    from_root: bool,
    names: Vec<(&'a str, usize)>,
}

fn names(path: &str, side: Side) -> Result<Names<'_>, Refusal> {
    if path.is_empty() {
        return Err(Refusal::new("the path is empty"));
    }
    if path.contains('\0') {
        return Err(Refusal::new("the path has a zero byte in it"));
    }
    if path.len() > MOST_PATH_BYTES {
        return Err(Refusal::new("the path is too long"));
    }
    let mut end = 0;
    let parts = path.split('/').map(|name| {
        let at = end + name.len();
        end = at + 1;
        (name, at)
    });
    let parts: Vec<_> = parts.collect();
    if parts.last().is_none_or(|(name, _)| matches!(*name, "" | "." | "..")) {
        return Err(side.is_folder());
    }
    if parts.iter().any(|(name, _)| *name == "..") {
        return Err(Refusal::new("the path has a .. in it, which is not followed"));
    }
    let names = parts.into_iter().filter(|(name, _)| !matches!(*name, "" | ".")).collect();
    Ok(Names { from_root: path.starts_with('/'), names })
}

/// A name in an open folder, whether there is anything by that name or not.
pub struct Place<'a> {
    folder: OwnedFd,
    name: CString,
    path: &'a str,
    side: Side,
}

impl<'a> Place<'a> {
    pub fn find(path: &'a str, side: Side, home: Option<&Path>) -> Result<Self, Refusal> {
        let Names { from_root, mut names } = names(path, side)?;
        let start = match home {
            _ if from_root => Path::new("/"),
            Some(home) if home.is_absolute() => home,
            _ => return Err(Refusal::new("the path is relative, and the user has no home folder")),
        };
        let mut folder = sys::open_start(start)
            .map_err(|error| Refusal::new(format!("the folder it starts in can't be opened: {error}")))?;
        let as_c =
            |name: &str| CString::new(name).map_err(|_| Refusal::new("the path has a zero byte in it"));
        let (last, _) = names.pop().ok_or_else(|| side.is_folder())?;
        for (name, end) in names {
            let name = as_c(name)?;
            folder = sys::open_folder_at(folder.as_fd(), &name).map_err(|error| {
                match sys::look_at(folder.as_fd(), &name) {
                    Ok(Kind::Link) => Refusal::link("a folder of the path", &path[..end]),
                    Ok(Kind::File { .. } | Kind::Special) => {
                        Refusal::new("a folder of the path is not a folder")
                    }
                    Ok(Kind::Folder) | Err(_) => {
                        Refusal::new(format!("a folder of the path can't be opened: {error}"))
                    }
                }
            })?;
        }
        Ok(Self { folder, name: as_c(last)?, path, side })
    }

    /// The open folder, which stays the same one wherever it is moved to.
    pub fn folder(&self) -> BorrowedFd<'_> {
        self.folder.as_fd()
    }

    /// Says why a file can't have this place, as far as that is known before one is made.
    pub fn check(&self) -> Result<(), Refusal> {
        self.permissions().map(drop)
    }

    /// The permission bits of the file that is there. Anything else than a file is refused.
    fn permissions(&self) -> Result<Option<u32>, Refusal> {
        match sys::look_at(self.folder.as_fd(), &self.name) {
            Ok(Kind::File { permissions }) => Ok(Some(permissions)),
            Ok(Kind::Folder) => Err(self.side.is_folder()),
            Ok(Kind::Link) => Err(self.link()),
            Ok(Kind::Special) => Err(self.special()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Refusal::new(format!("{} can't be looked at: {error}", self.side.name()))),
        }
    }

    fn link(&self) -> Refusal {
        Refusal::link(self.side.name(), self.path)
    }

    fn special(&self) -> Refusal {
        Refusal::new(format!(
            "{} is a pipe, a socket or a device, and only files are copied",
            self.side.name()
        ))
    }

    /// Opens the file that is there for reading.
    pub fn open(&self) -> Result<File, Refusal> {
        let failed = |error: io::Error| Refusal::new(format!("source can't be opened: {error}"));
        // First, as only opening a device can already do something.
        if self.permissions()?.is_none() {
            return Err(Refusal::new("source is not there"));
        }
        let file = sys::open_file_at(self.folder.as_fd(), &self.name).map_err(|error| {
            if error.raw_os_error() == Some(libc::ELOOP) { self.link() } else { failed(error) }
        })?;
        // Another could have taken its place since.
        if file.metadata().map_err(failed)?.is_file() { Ok(file) } else { Err(self.special()) }
    }

    /// Makes a file beside it, by a name that nobody can guess, to be given this place once it is whole.
    pub fn begin(&self, temporary: &str) -> Result<Begun<'_>, Refusal> {
        self.permissions()?;
        let name = temporary_name(temporary)?;
        let file = sys::create_file_at(self.folder.as_fd(), &name).map_err(|error| {
            Refusal::new(format!("no file can be made in the destination's folder: {error}"))
        })?;
        Ok(Begun { place: self, name, file, asked: None, written: 0, unsynced: 0, is_there: true })
    }

    /// Removes what a process that was killed left of [`begin`](Self::begin) or a staged directory
    /// copy in its [`folder`](Self::folder). It is that open folder and no path, as another folder
    /// can have the path by now, and to find no unfinished entry in that one says nothing.
    pub fn clear_in_folder(folder: BorrowedFd<'_>, temporary: &str) -> Result<(), Refusal> {
        let name = temporary_name(temporary)?;
        let Err(error) = sys::remove_at(folder, &name) else { return Ok(()) };
        // A disk that can't be written to says so before it says that there is no such file.
        match sys::look_at(folder, &name) {
            Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(()),
            Ok(Kind::Folder) => remove_dir_tree_at(folder, &name),
            _ => Err(Refusal::new(format!("the unfinished file can't be removed: {error}"))),
        }
    }
}

pub(crate) fn temporary_name(name: &str) -> Result<CString, Refusal> {
    let is_one = name.starts_with(".gh-cp-") && name.ends_with(".tmp") && !name.contains('/');
    let name = CString::new(name).ok().filter(|_| is_one);
    name.ok_or_else(|| Refusal::new("the copy got no name for its unfinished file"))
}

/// Recursively removes a directory named `name` inside `parent`, strictly confined beneath `parent`.
///
/// Never follows symlinks, refuses `Kind::Link` entries, and restores `0o700` on directories so
/// read-only staged subtrees can be unlinked cleanly.
pub(crate) fn remove_dir_tree_at(parent: BorrowedFd<'_>, name: &CStr) -> Result<(), Refusal> {
    remove_dir_tree_depth(parent, name, 0)
}

fn remove_dir_tree_depth(parent: BorrowedFd<'_>, name: &CStr, depth: usize) -> Result<(), Refusal> {
    if depth > MAX_REMOVE_DEPTH {
        return Err(Refusal::new("the unfinished directory is nested too deeply to remove"));
    }
    let dir = match sys::open_dir_at(parent, name) {
        Ok(dir) => dir,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => {
            if let Err(chmod_err) = sys::chmod_dir_at_owner_rwx(parent, name) {
                return classify_dir_open_error(parent, name, chmod_err);
            }
            match sys::open_dir_at(parent, name) {
                Ok(dir) => dir,
                Err(missing) if missing.kind() == ErrorKind::NotFound => return Ok(()),
                Err(retry_err) => return classify_dir_open_error(parent, name, retry_err),
            }
        }
        Err(error) => return classify_dir_open_error(parent, name, error),
    };
    let _ = sys::chmod_fd(dir.as_fd(), 0o700);
    let entries = sys::read_dir_names(dir.as_fd())
        .map_err(|error| Refusal::new(format!("the unfinished directory can't be read: {error}")))?;
    for entry in entries {
        match sys::look_at(dir.as_fd(), &entry) {
            Err(missing) if missing.kind() == ErrorKind::NotFound => {}
            Ok(Kind::Folder) => remove_dir_tree_depth(dir.as_fd(), &entry, depth + 1)?,
            Ok(Kind::Link) => {
                return Err(Refusal::new(
                    "an unfinished directory entry is a symbolic link, and links are not followed",
                ));
            }
            Ok(Kind::File { .. } | Kind::Special) => match sys::remove_at(dir.as_fd(), &entry) {
                Ok(()) => {}
                Err(missing) if missing.kind() == ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(Refusal::new(format!("the unfinished file can't be removed: {error}")));
                }
            },
            Err(error) => {
                return Err(Refusal::new(format!("the unfinished entry can't be looked at: {error}")));
            }
        }
    }
    drop(dir);
    match sys::remove_dir_at(parent, name) {
        Ok(()) => Ok(()),
        Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Refusal::new(format!("the unfinished directory can't be removed: {error}"))),
    }
}

/// Returns `Ok(())` if the entry vanished concurrently, or a refusal explaining the symlink/open failure.
fn classify_dir_open_error(parent: BorrowedFd<'_>, name: &CStr, error: io::Error) -> Result<(), Refusal> {
    match sys::look_at(parent, name) {
        Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(()),
        Ok(Kind::Link) => {
            Err(Refusal::new("an unfinished directory entry is a symbolic link, and links are not followed"))
        }
        _ => Err(Refusal::new(format!("the unfinished directory can't be opened: {error}"))),
    }
}

/// A file that isn't whole yet. Dropped, it is removed, and what is at its place stays as it was.
pub struct Begun<'a> {
    place: &'a Place<'a>,
    name: CString,
    file: File,
    /// The permission bits it is to have, if the host said any.
    asked: Option<u32>,
    written: u64,
    unsynced: u64,
    is_there: bool,
}

impl Begun<'_> {
    /// Has the file get these permissions in the end, whatever the ones of the file before it were. That it
    /// runs as its owner or its group, or is sticky, isn't the host's to say.
    pub fn ask_for_mode(&mut self, mode: u32) {
        self.asked = Some(mode & PERMISSION_BITS);
    }

    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.write_all(bytes)?;
        self.written += bytes.len() as u64;
        self.unsynced += bytes.len() as u64;
        if self.unsynced >= SYNC_EVERY {
            self.file.sync_data()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    /// Puts it in its place, in one step, and says how long it is. `goes_on` is asked at the last moment
    /// before that, and `None` is that it didn't.
    ///
    /// Unless it was [asked for others](Self::ask_for_mode), it takes over who may do what with the file that
    /// was there, but not that it runs as its owner. It is an error only if it can't have those asked for.
    pub fn finish(mut self, goes_on: impl FnOnce() -> bool) -> Result<Option<u64>, Refusal> {
        let failed = |error: io::Error| Refusal::new(format!("destination can't be written: {error}"));
        let permissions = self.place.permissions()?;
        let permissions = self.asked.or(permissions).unwrap_or_else(sys::usual_permissions);
        // By the open file and not its name, which could be another's by now, and past the umask.
        let set = self.file.set_permissions(Permissions::from_mode(permissions));
        // Some file systems have none, and then the file has what they give every file. That will do unless
        // the host said which ones it is to have.
        if let (Some(_), Err(error)) = (self.asked, set) {
            return Err(Refusal::new(format!("destination can't get the permissions asked for: {error}")));
        }
        self.file.sync_all().map_err(failed)?;
        // It took its time, so what is there is looked at again. A link that comes only now would be
        // replaced and not followed.
        self.place.permissions()?;
        if !goes_on() {
            return Ok(None);
        }
        sys::rename_at(self.place.folder.as_fd(), &self.name, &self.place.name).map_err(failed)?;
        self.is_there = false;
        Ok(Some(self.written))
    }
}

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if self.is_there {
            // If it can't be, the agent tries again.
            let _ = sys::remove_at(self.place.folder.as_fd(), &self.name);
        }
    }
}

#[cfg(test)]
#[path = "place_tests.rs"]
mod tests;

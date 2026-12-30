//! How the folder of a copy is opened, made, given its place and removed, on the native calls of
//! [`place`](super::place) and by the same rules: each name is opened in the open folder that it is in, and no
//! link, junction or mount point is followed. So no path is ever too long for Windows either. What is done with
//! that, and when, is in [`dir_copy`](super::dir_copy).
//!
//! Windows can't be told to delete a folder with something in it once it is closed, as it is for a single file.
//! So all of an unfinished one stays if this process is ended, until the agent has another one remove it.

use super::copy::{Names, Refusal, Side, dir_names};
use super::dir_copy::{DirSource, DirTarget, Folder, Unfinished, remove_all};
use super::job::{done, is_error};
use super::listing::{IS_FOLDER, IS_LINK, Kind, Listed, part, read_listing};
use super::place::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, LOOK, READ, SHARE_ALL, SYNC_EVERY,
    Way, kind_of, only_temporary, open_at, open_folder_at, open_start, rename, set_deleted, walk,
};
use guesthouse_guest_exec::CpFailureKind;
use std::fs::File;
use std::io::{Error, ErrorKind, Result as IoResult, Write};
use std::mem::offset_of;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::thread;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_SHARING_VIOLATION,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_FULL_DIR_INFO,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_TRAVERSE, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FileBasicInfo, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, GetFileInformationByHandle, GetFileInformationByHandleEx,
    SetFileInformationByHandle,
};

/// How often a whole folder is tried to be given its place. Windows doesn't while anything in it is open, and
/// a virus scanner looks at new files for a moment.
const PLACE_TRIES: u32 = 100;
const PLACE_PAUSE: Duration = Duration::from_millis(50);

/// So much of a listing is read at once.
const LISTING_BYTES: usize = 64 * 1024;

const _: () = {
    assert!(part::NEXT == offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset));
    assert!(part::ATTRIBUTES == offset_of!(FILE_FULL_DIR_INFO, FileAttributes));
    assert!(part::NAME_LENGTH == offset_of!(FILE_FULL_DIR_INFO, FileNameLength));
    assert!(part::NAME == offset_of!(FILE_FULL_DIR_INFO, FileName));
    assert!(IS_FOLDER == FILE_ATTRIBUTE_DIRECTORY && IS_LINK == FILE_ATTRIBUTE_REPARSE_POINT);
};

const LIST: Way = Way {
    access: FILE_LIST_DIRECTORY | FILE_TRAVERSE | FILE_READ_ATTRIBUTES,
    share: SHARE_ALL,
    disposition: FILE_OPEN,
    options: FILE_DIRECTORY_FILE,
};
const NEW_FOLDER: Way = Way { disposition: FILE_CREATE, ..LIST };
/// The unfinished folder itself. Nobody else can move or delete it meanwhile.
const STAGE: Way = Way {
    access: LIST.access | FILE_WRITE_ATTRIBUTES | DELETE,
    share: FILE_SHARE_READ | FILE_SHARE_WRITE,
    ..NEW_FOLDER
};
const NEW_FILE: Way = Way {
    access: FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_READ_ATTRIBUTES,
    share: FILE_SHARE_READ | FILE_SHARE_DELETE,
    disposition: FILE_CREATE,
    options: FILE_NON_DIRECTORY_FILE,
};
/// Whatever it is. For a file, the right to list is the one to read it.
const REMOVE: Way = Way {
    access: DELETE | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
    options: 0,
    ..LIST
};

/// Something that is open: a folder, or whatever is about to be removed.
pub struct Open(OwnedHandle);

/// Windows wants an entry's numbers at a multiple of eight.
#[repr(align(8))]
struct Listing([u8; LISTING_BYTES]);

impl Folder for Open {
    fn list(&self, most: usize) -> IoResult<Vec<Listed>> {
        let mut listing = Box::new(Listing([0; LISTING_BYTES]));
        let (mut found, mut class) = (Vec::new(), FileFullDirectoryRestartInfo);
        while found.len() < most {
            // SAFETY: the handle is open, and the buffer is aligned for this class and as long as said.
            let read = done(unsafe {
                GetFileInformationByHandleEx(
                    self.0.as_raw_handle(),
                    class,
                    listing.0.as_mut_ptr().cast(),
                    LISTING_BYTES as u32,
                )
            });
            match read {
                Ok(()) => read_listing(&listing.0, most, &mut found)?,
                Err(error) if is_error(&error, ERROR_NO_MORE_FILES) => break,
                // The root of an empty drive has not even an entry for itself.
                Err(error)
                    if class == FileFullDirectoryRestartInfo && is_error(&error, ERROR_FILE_NOT_FOUND) =>
                {
                    break;
                }
                Err(error) => return Err(error),
            }
            class = FileFullDirectoryInfo;
        }
        Ok(found)
    }

    fn open_folder(&self, name: &str) -> IoResult<(Kind, Self)> {
        open_folder_at(&self.0, name, LIST).map(|(kind, folder)| (kind, Self(folder)))
    }
}

impl DirSource for Open {
    type File = File;

    fn open_file(&self, name: &str) -> IoResult<(Kind, u64, File)> {
        let handle = open_at(&self.0, name, READ)?;
        let kind = kind_of(&handle)?;
        let file = File::from(handle);
        Ok((kind, file.metadata()?.len(), file))
    }
}

/// A file in the unfinished folder.
pub struct NewFile {
    file: File,
    unsynced: u64,
}

impl Write for NewFile {
    fn write(&mut self, bytes: &[u8]) -> IoResult<usize> {
        let written = self.file.write(bytes)?;
        self.unsynced += written as u64;
        if self.unsynced >= SYNC_EVERY {
            self.file.sync_data()?;
            self.unsynced = 0;
        }
        Ok(written)
    }

    fn flush(&mut self) -> IoResult<()> {
        self.file.flush()
    }
}

impl Unfinished for Open {
    type File = NewFile;

    fn make_folder(&self, name: &str) -> IoResult<Self> {
        open_at(&self.0, name, NEW_FOLDER).map(Self)
    }

    fn make_file(&self, name: &str) -> IoResult<NewFile> {
        Ok(NewFile { file: open_at(&self.0, name, NEW_FILE)?.into(), unsynced: 0 })
    }

    fn keep(NewFile { file, .. }: NewFile) -> IoResult<()> {
        file.sync_all()
    }

    fn open_to_remove(&self, name: &str) -> IoResult<(Kind, Self)> {
        let found = open_at(&self.0, name, REMOVE)?;
        Ok((kind_of(&found)?, Self(found)))
    }

    fn remove(&self) -> IoResult<()> {
        make_writable(&self.0)?;
        set_deleted(&self.0, true)
    }
}

/// Windows deletes nothing that is read-only.
fn make_writable(handle: &OwnedHandle) -> IoResult<()> {
    let mut about = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open, and the structure is written during the call.
    done(unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut about) })?;
    if about.dwFileAttributes & FILE_ATTRIBUTE_READONLY == 0 {
        return Ok(());
    }
    // Zero would leave them as they are, as it does the times.
    let attributes = match about.dwFileAttributes & !FILE_ATTRIBUTE_READONLY {
        0 => FILE_ATTRIBUTE_NORMAL,
        others => others,
    };
    let about = FILE_BASIC_INFO { FileAttributes: attributes, ..Default::default() };
    // SAFETY: the handle is open, and the structure is the one this class has, with its own size.
    done(unsafe {
        SetFileInformationByHandle(
            handle.as_raw_handle(),
            FileBasicInfo,
            (&raw const about).cast(),
            size_of_val(&about) as u32,
        )
    })
}

fn tag_link_policy(error: Refusal) -> Refusal {
    if !error.skipped.is_empty() { error.with_kind(CpFailureKind::PolicyDenied) } else { error }
}

/// Opens the folder that is copied out of the guest. `home` is where a path without a drive starts.
pub fn open_source(path: &str, home: Option<&str>) -> Result<Open, Refusal> {
    let failed = |error: Error| Refusal::new(format!("source can't be opened: {error}"));
    let Names { drive, names: mut below } = dir_names(path, Side::Source)?;
    let last = below.pop();
    let folder = walk(open_start(drive, home, Side::Source)?, path, &below).map_err(tag_link_policy)?;
    let Some((name, _)) = last else {
        // The drive's root or the user's folder. Without a name it is opened once more, to be listed.
        return open_at(&folder, "", LIST).map(Open).map_err(failed);
    };
    match open_folder_at(&folder, name, LIST) {
        Ok((Kind::Folder, source)) => Ok(Open(source)),
        Ok((Kind::Link, _)) => {
            Err(Refusal::link(Side::Source.name(), path).with_kind(CpFailureKind::PolicyDenied))
        }
        Ok((Kind::Special, _)) => {
            Err(Refusal::new("source is not a directory").with_kind(CpFailureKind::PolicyDenied))
        }
        Ok((Kind::File, _)) => Err(Refusal::new("source is not a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => Err(Refusal::new("source is not there")),
        Err(error) => Err(failed(error)),
    }
}

/// The place of a folder that is copied into the guest, where there may be nothing yet.
pub struct DirPlace<'a> {
    folder: OwnedHandle,
    name: &'a str,
    path: &'a str,
}

impl<'a> DirPlace<'a> {
    /// `home` is where a path without a drive starts.
    pub fn find(path: &'a str, home: Option<&str>) -> Result<Self, Refusal> {
        let Names { drive, names: mut below } = dir_names(path, Side::Destination)?;
        let (name, _) = below.pop().ok_or_else(|| Refusal::new("the destination has no name"))?;
        let folder =
            walk(open_start(drive, home, Side::Destination)?, path, &below).map_err(tag_link_policy)?;
        Ok(Self { folder, name, path })
    }

    /// The open folder that it is to be in, which stays the same one wherever it is moved to.
    pub fn folder(&self) -> &OwnedHandle {
        &self.folder
    }

    /// Refuses a place that is taken, by whatever it is.
    pub fn check(&self) -> Result<(), Refusal> {
        match open_at(&self.folder, self.name, LOOK).and_then(|handle| kind_of(&handle)) {
            Ok(Kind::Link) => {
                Err(Refusal::link(Side::Destination.name(), self.path).with_kind(CpFailureKind::PolicyDenied))
            }
            Ok(Kind::File | Kind::Folder | Kind::Special) => Err(is_taken()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Refusal::new(format!("destination can't be looked at: {error}"))),
        }
    }

    /// Makes an empty folder beside it, by a name that nobody can guess, to be given this place once it is
    /// whole. It is for [`take_dir`](super::dir_copy::take_dir), which also removes it.
    pub fn begin(&self, temporary: &str) -> Result<BegunDir<'_>, Refusal> {
        self.check()?;
        only_temporary(temporary)?;
        let made = open_at(&self.folder, temporary, STAGE).map_err(|error| {
            Refusal::new(format!("no folder can be made in the destination's folder: {error}"))
        })?;
        Ok(BegunDir { place: self, folder: Open(made) })
    }
}

fn is_taken() -> Refusal {
    Refusal::new("destination already exists; refusing to overwrite or merge into an existing path")
}

/// A folder that isn't whole yet, with the place it is for.
pub struct BegunDir<'a> {
    place: &'a DirPlace<'a>,
    folder: Open,
}

impl DirTarget for BegunDir<'_> {
    type Folder = Open;

    fn folder(&self) -> &Open {
        &self.folder
    }

    fn finish(&mut self, goes_on: impl Fn() -> bool) -> Result<bool, Refusal> {
        let mut tries = 0;
        loop {
            self.place.check()?;
            if !goes_on() {
                return Ok(false);
            }
            let error = match rename(&self.folder.0, &self.place.folder, self.place.name, false) {
                Ok(()) => return Ok(true),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => return Err(is_taken()),
                Err(error) => error,
            };
            tries += 1;
            let is_held =
                [ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION].iter().any(|&code| is_error(&error, code));
            if !is_held || tries >= PLACE_TRIES {
                return Err(Refusal::new(format!("destination can't be written: {error}")));
            }
            thread::sleep(PLACE_PAUSE);
        }
    }
}

/// Removes the unfinished folder of that name from the open folder it is in. If it is something else by now,
/// that stays.
pub fn remove_folder(folder: &OwnedHandle, temporary: &str) -> IoResult<()> {
    let left = open_at(folder, temporary, REMOVE)?;
    match kind_of(&left)? {
        Kind::Folder => remove_all(&Open(left)),
        _ => Err(Error::other("it is no folder any more")),
    }
}

#[cfg(test)]
#[path = "place_dir_tests.rs"]
mod tests;

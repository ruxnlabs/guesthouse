//! Where a copy reads or writes its one file. All of it is done by the copy's worker, with the rights of
//! the user at the desktop.
//!
//! The path is walked one name at a time from the root of its drive, each opened by its name in the open
//! folder before it, as only Windows' own native calls can. No link, junction or mount point is followed,
//! neither on the way nor at the end. So there is no moment between a look and an open at which a folder
//! could be swapped for a link, and the file is where the path says or the copy is refused.
//!
//! A file that isn't whole yet is one that Windows was told to delete once it is closed, which it also
//! is when this process is ended. That is only taken back when the file is given its place. A process that
//! is ended in that moment, or right after it made the file, leaves it, so the agent has another one remove
//! it by its name from the folder it was made in ([`remove_temporary_in_folder`]). That is the open folder
//! and no path, as another folder can have the path by then.
//!
//! A whole folder is copied by [`place_dir`](super::place_dir), on the same calls.

use super::copy::{Names, Refusal, Side, is_temporary_name, names, put_in_place};
use super::dir_copy::{REMOVE_PAUSE, REMOVE_TRIES};
use super::job::{done, is_error};
pub use super::listing::Kind;
use super::place_dir::remove_folder;
use crate::broker::windows::sys::wide;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Error, ErrorKind, Result as IoResult, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::thread;
use windows_sys::Win32::Foundation::{
    ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, HANDLE, INVALID_HANDLE_VALUE, NTSTATUS,
    OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, STATUS_INVALID_INFO_CLASS, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_RENAME_INFO, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, FILE_WRITE_DATA, FileDispositionInfo,
    GetFileInformationByHandle, GetFileType, OPEN_EXISTING, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

/// So much of a file may wait to get to the disk, as a copy can't be ended while it waits for that.
pub(super) const SYNC_EVERY: u64 = 32 * 1024 * 1024;

pub(super) const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

// The native calls' own numbers and structure, as in Windows' DDK.
pub(super) const FILE_OPEN: u32 = 1;
pub(super) const FILE_CREATE: u32 = 2;
pub(super) const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
pub(super) const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_OPEN_REPARSE_POINT: u32 = 0x20_0000;
const FILE_RENAME_INFORMATION: i32 = 10;
const FILE_RENAME_INFORMATION_EX: i32 = 65;
/// In one step even while somebody has the old file open, if they let it be deleted.
const RENAME_REPLACE: u32 = 0x1 | 0x2;

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: HANDLE,
    object_name: *const UNICODE_STRING,
    attributes: u32,
    security_descriptor: *const c_void,
    security_quality_of_service: *const c_void,
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        handle: *mut HANDLE,
        access: u32,
        object: *const ObjectAttributes,
        status: *mut IO_STATUS_BLOCK,
        allocation_size: *const i64,
        attributes: u32,
        share: u32,
        disposition: u32,
        options: u32,
        extended: *const c_void,
        extended_length: u32,
    ) -> NTSTATUS;

    fn NtSetInformationFile(
        file: HANDLE,
        status: *mut IO_STATUS_BLOCK,
        information: *const c_void,
        length: u32,
        class: i32,
    ) -> NTSTATUS;
}

fn nt(status: NTSTATUS) -> IoResult<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: it only looks a number up.
    Err(Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32))
}

/// How a name in a folder is opened.
#[derive(Clone, Copy)]
pub(super) struct Way {
    pub access: u32,
    pub share: u32,
    pub disposition: u32,
    pub options: u32,
}

pub(super) const LOOK: Way =
    Way { access: FILE_READ_ATTRIBUTES, share: SHARE_ALL, disposition: FILE_OPEN, options: 0 };
const FOLDER: Way =
    Way { access: FILE_TRAVERSE | FILE_READ_ATTRIBUTES, options: FILE_DIRECTORY_FILE, ..LOOK };
pub(super) const READ: Way =
    Way { access: FILE_READ_DATA | FILE_READ_ATTRIBUTES, options: FILE_NON_DIRECTORY_FILE, ..LOOK };
/// The right to delete is what renaming it takes too.
const NEW: Way = Way {
    access: FILE_WRITE_DATA | FILE_APPEND_DATA | FILE_READ_ATTRIBUTES | DELETE,
    share: FILE_SHARE_READ | FILE_SHARE_DELETE,
    disposition: FILE_CREATE,
    options: FILE_NON_DIRECTORY_FILE,
};

/// To have it deleted. Anything can be opened so, to see what it is.
const REMOVE: Way = Way { access: DELETE | FILE_READ_ATTRIBUTES, ..LOOK };

/// Opens what has that one name in the folder. A link is opened itself and not what is behind it.
pub(super) fn open_at(folder: &OwnedHandle, name: &str, way: Way) -> IoResult<OwnedHandle> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let length =
        u16::try_from(size_of_val(&units[..])).map_err(|_| Error::from(ErrorKind::InvalidFilename))?;
    let name = UNICODE_STRING { Length: length, MaximumLength: length, Buffer: units.as_ptr().cast_mut() };
    let object = ObjectAttributes {
        length: size_of::<ObjectAttributes>() as u32,
        root_directory: folder.as_raw_handle(),
        object_name: &name,
        attributes: OBJ_CASE_INSENSITIVE,
        security_descriptor: null(),
        security_quality_of_service: null(),
    };
    let mut handle: HANDLE = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: every pointer is to a value that outlives the call, and the name is as long as said.
    nt(unsafe {
        NtCreateFile(
            &mut handle,
            way.access | SYNCHRONIZE,
            &object,
            &mut status,
            null(),
            FILE_ATTRIBUTE_NORMAL,
            way.share,
            way.disposition,
            way.options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    })?;
    // SAFETY: the call succeeded, so the handle is open and nobody else's.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// The root of a drive, by its letter.
fn open_root(drive: char) -> IoResult<OwnedHandle> {
    let path = wide(&format!(r"\\?\{drive}:\"));
    // SAFETY: the path ends with a nul, and all else is plain values.
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FOLDER.access | SYNCHRONIZE,
            SHARE_ALL,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(Error::last_os_error());
    }
    // SAFETY: the call succeeded, so the handle is open and nobody else's.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

/// What `handle` stands for. This queries Windows synchronously, so callers in the SYSTEM agent that check
/// an untrusted handle from a worker ([`super::handover::take_folder`]) run it with a time limit.
pub fn kind_of(handle: &OwnedHandle) -> IoResult<Kind> {
    // SAFETY: the handle is open.
    if unsafe { GetFileType(handle.as_raw_handle()) } != FILE_TYPE_DISK {
        return Ok(Kind::Special);
    }
    let mut about = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open, and the structure is written during the call.
    done(unsafe { GetFileInformationByHandle(handle.as_raw_handle(), &mut about) })?;
    Ok(if about.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Kind::Link
    } else if about.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Folder
    } else {
        Kind::File
    })
}

/// A name in an open folder, whether there is anything by that name or not.
pub struct Place<'a> {
    folder: OwnedHandle,
    name: &'a str,
    path: &'a str,
    side: Side,
}

impl<'a> Place<'a> {
    /// `home` is where a path without a drive starts.
    pub fn find(path: &'a str, side: Side, home: Option<&str>) -> Result<Self, Refusal> {
        let Names { drive, names: mut below } = names(path, side)?;
        let (last, _) = below.pop().ok_or_else(|| side.is_folder())?;
        let start = open_start(drive, home, side)?;
        Ok(Self { folder: walk(start, path, &below)?, name: last, path, side })
    }

    /// The open folder, which stays the same one wherever it is moved to.
    pub fn folder(&self) -> &OwnedHandle {
        &self.folder
    }

    /// Says why a file can't have this place, as far as that is known before one is made.
    pub fn check(&self) -> Result<(), Refusal> {
        self.is_file().map(drop)
    }

    /// Whether there is a file. Anything else is refused.
    fn is_file(&self) -> Result<bool, Refusal> {
        match open_at(&self.folder, self.name, LOOK).and_then(|handle| kind_of(&handle)) {
            Ok(kind) => self.only_file(kind).map(|()| true),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(Refusal::new(format!("{} can't be looked at: {error}", self.side.name()))),
        }
    }

    fn only_file(&self, kind: Kind) -> Result<(), Refusal> {
        match kind {
            Kind::File => Ok(()),
            Kind::Folder => Err(self.side.is_folder()),
            Kind::Link => Err(Refusal::link(self.side.name(), self.path)),
            Kind::Special => {
                Err(Refusal::new(format!("{} is a device, and only files are copied", self.side.name())))
            }
        }
    }

    /// Opens the file that is there for reading.
    pub fn open(&self) -> Result<File, Refusal> {
        let failed = |error: Error| Refusal::new(format!("source can't be opened: {error}"));
        if !self.is_file()? {
            return Err(Refusal::new("source is not there"));
        }
        let file = open_at(&self.folder, self.name, READ).map_err(failed)?;
        // Another could have taken its place since.
        self.only_file(kind_of(&file).map_err(failed)?)?;
        Ok(file.into())
    }

    /// Makes a file beside it, by a name that nobody can guess, to be given this place once it is whole.
    pub fn begin(&self, temporary: &str) -> Result<Begun<'_>, Refusal> {
        let failed =
            |error| Refusal::new(format!("no file can be made in the destination's folder: {error}"));
        self.is_file()?;
        only_temporary(temporary)?;
        let file = open_at(&self.folder, temporary, NEW).map(File::from).map_err(failed)?;
        // Without this it would stay if this process were ended.
        if let Err(error) = set_deleted(&file, true) {
            drop(file);
            // If this fails too, the agent has another worker try it.
            let _ = remove_temporary_in_folder(&self.folder, temporary);
            return Err(failed(error));
        }
        Ok(Begun { place: self, file, written: 0, unsynced: 0, is_whole: false })
    }
}

/// Removes the unfinished file or folder of that name from the open folder, if there is one. That is certain
/// once this is well: it is looked for again after it was deleted. A link of that name is none of ours, and
/// stays.
pub fn remove_temporary_in_folder(folder: &OwnedHandle, temporary: &str) -> Result<(), Refusal> {
    only_temporary(temporary)?;
    let mut tries = 0;
    loop {
        let removed = open_at(folder, temporary, REMOVE).and_then(|file| Ok((kind_of(&file)?, file)));
        let error = match removed {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => Some(error),
            Ok((Kind::File, file)) => set_deleted(&File::from(file), true).err(),
            Ok((Kind::Folder, left)) => {
                drop(left);
                remove_folder(folder, temporary).err()
            }
            Ok((Kind::Link | Kind::Special, _)) => {
                return Err(Refusal::new("what has the unfinished file's name is no file and no folder"));
            }
        };
        tries += 1;
        if tries >= REMOVE_TRIES {
            let why = error.map_or_else(|| "it is open elsewhere".to_owned(), |error| error.to_string());
            return Err(Refusal::new(format!("the unfinished file can't be removed: {why}")));
        }
        // The first look after it was deleted needs no wait, unless somebody else has it open.
        if error.is_some() || tries > 1 {
            thread::sleep(REMOVE_PAUSE);
        }
    }
}

pub(super) fn only_temporary(name: &str) -> Result<(), Refusal> {
    let why = || Refusal::new("the copy got no name for its unfinished file");
    is_temporary_name(name).then_some(()).ok_or_else(why)
}

/// The folder that a path starts at: the root of its drive or, without one, the user's folder `home`.
pub(super) fn open_start(
    drive: Option<char>,
    home: Option<&str>,
    side: Side,
) -> Result<OwnedHandle, Refusal> {
    if let Some(drive) = drive {
        return open_drive(drive);
    }
    let no_home = || Refusal::new("the path has no drive, and the user has no folder it could be in");
    let home = home.map(|home| home.trim_end_matches(['/', '\\'])).ok_or_else(no_home)?;
    let Names { drive, names } = names(home, side).map_err(|_| no_home())?;
    walk(open_drive(drive.ok_or_else(no_home)?)?, home, &names)
}

fn open_drive(drive: char) -> Result<OwnedHandle, Refusal> {
    open_root(drive).map_err(|error| Refusal::new(format!("the path's drive can't be opened: {error}")))
}

/// Opens what should be a folder by a `way` that is only for one, and says what it is.
pub(super) fn open_folder_at(folder: &OwnedHandle, name: &str, way: Way) -> IoResult<(Kind, OwnedHandle)> {
    let opened = open_at(folder, name, way).and_then(|next| Ok((kind_of(&next)?, next)));
    // A link to a file isn't opened as a folder, so it is looked at as it is.
    opened.or_else(|error| match open_at(folder, name, LOOK) {
        Ok(other) if kind_of(&other)? != Kind::Folder => Ok((kind_of(&other)?, other)),
        _ => Err(error),
    })
}

/// Goes down from `folder` by the names, which are of `path`.
pub(super) fn walk(
    mut folder: OwnedHandle,
    path: &str,
    names: &[(&str, usize)],
) -> Result<OwnedHandle, Refusal> {
    for (name, end) in names {
        folder = match open_folder_at(&folder, name, FOLDER) {
            Ok((Kind::Folder, next)) => next,
            Ok((Kind::Link, _)) => return Err(Refusal::link("a folder of the path", &path[..*end])),
            Ok((Kind::File | Kind::Special, _)) => {
                return Err(Refusal::new("a folder of the path is not a folder"));
            }
            Err(error) => return Err(Refusal::new(format!("a folder of the path can't be opened: {error}"))),
        };
    }
    Ok(folder)
}

/// Has the file deleted when its last handle is closed, or not. Nobody else can open it meanwhile.
pub(super) fn set_deleted(file: &impl AsRawHandle, is_deleted: bool) -> IoResult<()> {
    let about = FILE_DISPOSITION_INFO { DeleteFile: is_deleted };
    // SAFETY: the handle is open, and the structure is the one this class has, with its own size.
    done(unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&raw const about).cast(),
            size_of_val(&about) as u32,
        )
    })
}

/// Gives the open file or folder that name in the open folder. If something has the name already, that is an
/// error, or with `replaces` it is replaced if it is a file.
pub(super) fn rename(
    file: &impl AsRawHandle,
    folder: &OwnedHandle,
    name: &str,
    replaces: bool,
) -> IoResult<()> {
    let name: Vec<u16> = name.encode_utf16().collect();
    let name_at = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let bytes = name_at + size_of_val(&name[..]);
    // Words, so that the structure's handle is aligned. It is never shorter than the structure.
    let mut buffer = vec![0_u64; bytes.max(size_of::<FILE_RENAME_INFO>()).div_ceil(8)];
    let about = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: the buffer is zeroed, aligned, and long enough for the structure and the name in it.
    unsafe {
        (*about).Anonymous.Flags = if replaces { RENAME_REPLACE } else { 0 };
        (*about).RootDirectory = folder.as_raw_handle();
        (*about).FileNameLength = size_of_val(&name[..]) as u32;
        let place = about.cast::<u8>().add(name_at).cast::<u16>();
        std::ptr::copy_nonoverlapping(name.as_ptr(), place, name.len());
    }
    let length = size_of_val(&buffer[..]) as u32;
    let mut status = IO_STATUS_BLOCK::default();
    let mut set = |about: *const FILE_RENAME_INFO, class| {
        // SAFETY: the file is open, and the structure is the one of both classes, as long as said.
        nt(unsafe { NtSetInformationFile(file.as_raw_handle(), &mut status, about.cast(), length, class) })
    };
    match set(about, FILE_RENAME_INFORMATION_EX) {
        // A file system that doesn't know this class knows the older one, with a yes or no in its place.
        Err(error) if is_unknown(&error) => {
            // SAFETY: as above.
            unsafe {
                (*about).Anonymous.Flags = 0;
                (*about).Anonymous.ReplaceIfExists = replaces;
            }
            set(about, FILE_RENAME_INFORMATION)
        }
        renamed => renamed,
    }
}

fn is_unknown(error: &Error) -> bool {
    // SAFETY: it only looks a number up.
    let unknown_class = unsafe { RtlNtStatusToDosError(STATUS_INVALID_INFO_CLASS) };
    [ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, unknown_class].iter().any(|code| is_error(error, *code))
}

/// A file that isn't whole yet. Dropped, it is gone, and what is at its place stays as it was.
pub struct Begun<'a> {
    place: &'a Place<'a>,
    file: File,
    written: u64,
    unsynced: u64,
    is_whole: bool,
}

impl Begun<'_> {
    pub fn write(&mut self, bytes: &[u8]) -> IoResult<()> {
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
    pub fn finish(mut self, goes_on: impl FnOnce() -> bool) -> Result<Option<u64>, Refusal> {
        let failed = |error: Error| Refusal::new(format!("destination can't be written: {error}"));
        self.file.sync_all().map_err(failed)?;
        // It took its time, so what is there is looked at again. A link that comes only now would be
        // replaced and not followed.
        self.place.is_file()?;
        if !goes_on() {
            return Ok(None);
        }
        let rename = || rename(&self.file, &self.place.folder, self.place.name, true);
        put_in_place(|is_deleted| set_deleted(&self.file, is_deleted), rename).map_err(failed)?;
        self.is_whole = true;
        Ok(Some(self.written))
    }
}

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if !self.is_whole {
            // It mostly is so already.
            let _ = set_deleted(&self.file, true);
        }
    }
}

#[cfg(test)]
#[path = "place_tests.rs"]
pub mod tests;

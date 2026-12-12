//! Where dropped files wait for their drag: a folder for each drop, under the user's own.

use super::Failure;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, MoveFileW};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, FOLDERID_LocalAppData, SHGetKnownFolderPath};
use windows_sys::core::GUID;

/// A program that was handed a file may read it long after the drop, a browser's upload for one,
/// so a drop is kept for a day and not removed when its drag ends.
const KEPT: Duration = Duration::from_secs(24 * 60 * 60);

pub struct Dropped {
    root: PathBuf,
    /// Where the files of a drop that had no drag go.
    desktop: PathBuf,
}

impl Dropped {
    pub fn new(root: PathBuf, desktop: PathBuf) -> Self {
        Dropped { root, desktop }
    }

    /// The user's: `Guesthouse\Dropped` in their local application data.
    pub fn of_user() -> Self {
        let root = known_folder(&FOLDERID_LocalAppData).join("Guesthouse").join("Dropped");
        Dropped::new(root, known_folder(&FOLDERID_Desktop))
    }

    /// The folder of a drop, whose name is letters and digits only.
    pub fn folder(&self, drop: &str) -> Result<PathBuf, Failure> {
        // .NET looks at each half of a letter beyond the first 65536 on its own, as neither.
        if !drop.chars().all(|letter| letter.is_alphanumeric() && letter.len_utf16() == 1) {
            return Err("not a drop's name".into());
        }
        Ok(self.root.join(drop))
    }

    /// A name from the host, which uses / between folders. Nothing in it may lead out of the drop.
    pub fn inside(&self, drop: &str, name: &str) -> Result<PathBuf, Failure> {
        let mut path = self.folder(drop)?;
        for part in name.split('/') {
            if part.is_empty() || part == "." || part == ".." || part.chars().any(refused_in_name) {
                return Err("not a file's name".into());
            }
            path.push(part);
        }
        Ok(path)
    }

    /// Removes the drops older than [`KEPT`].
    pub fn remove_old(&self) {
        if let Some(before) = SystemTime::now().checked_sub(KEPT) {
            self.remove_made_before(before);
        }
    }

    /// Removes the drops made before then.
    pub fn remove_made_before(&self, before: SystemTime) {
        let Ok(entries) = fs::read_dir(&self.root) else { return };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else { continue };
            if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY == 0 {
                continue;
            }
            if metadata.created().is_ok_and(|created| created < before) {
                remove(&entry.path());
            }
        }
    }

    /// Moves what is in a drop to the Desktop, by a name that is free there, and removes the drop.
    pub fn move_to_desktop(&self, folder: &Path) -> io::Result<()> {
        let entries = fs::read_dir(folder)?.collect::<io::Result<Vec<_>>>()?;
        for entry in entries {
            let target = free_name(&self.desktop, &entry.file_name());
            let from = wide(entry.path().as_os_str());
            let to = wide(target.as_os_str());
            // SAFETY: both names end with a nul. A file may go to another drive, as .NET's File.Move
            // lets it, and a folder can't, as with its Directory.Move.
            if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        remove(folder);
        Ok(())
    }
}

/// A folder and all in it, as far as it can be removed.
pub fn remove(folder: &Path) {
    let _ = fs::remove_dir_all(folder);
}

pub fn remove_if_empty(folder: &Path) {
    let _ = fs::remove_dir(folder);
}

/// What .NET's Path.GetInvalidFileNameChars has.
fn refused_in_name(letter: char) -> bool {
    matches!(letter, '\0'..='\x1f' | '"' | '<' | '>' | '|' | ':' | '*' | '?' | '\\' | '/')
}

/// `name` in `folder`, or with ` (2)`, ` (3)` and on before its ending, the first that isn't there.
pub fn free_name(folder: &Path, name: &OsStr) -> PathBuf {
    let mut target = folder.join(name);
    let letters: Vec<u16> = name.encode_wide().collect();
    let (stem, ending) = stem_and_ending(&letters);
    let mut copy = 2;
    while fs::symlink_metadata(&target).is_ok() {
        let mut free = stem.to_vec();
        free.extend(format!(" ({copy})").encode_utf16());
        free.extend_from_slice(ending);
        target = folder.join(OsString::from_wide(&free));
        copy += 1;
    }
    target
}

/// A name as .NET's Path.GetFileNameWithoutExtension and Path.GetExtension part it: at the last
/// dot, with no ending when the dot is last.
pub fn stem_and_ending(name: &[u16]) -> (&[u16], &[u16]) {
    match name.iter().rposition(|&letter| letter == u16::from(b'.')) {
        Some(dot) if dot + 1 < name.len() => (&name[..dot], &name[dot..]),
        Some(dot) => (&name[..dot], &[]),
        None => (name, &[]),
    }
}

pub fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain([0]).collect()
}

/// One of the user's folders, or nothing, as .NET's Environment.GetFolderPath gives it.
fn known_folder(id: &GUID) -> PathBuf {
    let mut path = std::ptr::null_mut();
    // SAFETY: Windows writes a pointer to the path it allocated, which is freed below.
    let found = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut path) } == 0;
    let mut folder = PathBuf::new();
    if found && !path.is_null() {
        // SAFETY: the path ends with a nul.
        let length = (0..).take_while(|&at| unsafe { *path.add(at) } != 0).count();
        // SAFETY: as many letters as are before the nul.
        folder = PathBuf::from(OsString::from_wide(unsafe { std::slice::from_raw_parts(path, length) }));
    }
    // SAFETY: what Windows allocated, or null, which is let be.
    unsafe { CoTaskMemFree(path as *const _) };
    folder
}

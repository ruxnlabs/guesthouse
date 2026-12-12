//! What the last drag out of the screen carried: the host may ask for these files and no others.

use super::wire::pack;
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT};

/// The most files and folders one drag lists.
const MOST_ENTRIES: usize = 100_000;

pub struct Offer {
    /// Each file and folder by its name in the drag, with / between folders.
    files: HashMap<String, PathBuf>,
    /// A line for each: `file SIZE NAME` or `folder 0 NAME`, with the name in Base64.
    listing: String,
}

impl Offer {
    pub fn new(paths: &[PathBuf]) -> Self {
        let mut offer = Offer { files: HashMap::new(), listing: String::new() };
        for path in paths {
            let name = offer.free_name(&leaf(path.as_os_str()));
            offer.add(path, name);
        }
        offer
    }

    pub fn listing(&self) -> &str {
        &self.listing
    }

    pub fn path_of(&self, name: &str) -> Option<PathBuf> {
        self.files.get(name).cloned()
    }

    /// Two things dragged may have the same name: the second is called `NAME (2)`.
    fn free_name(&self, name: &str) -> String {
        let mut free = name.to_owned();
        let mut copy = 2;
        while self.files.contains_key(&free) {
            free = format!("{name} ({copy})");
            copy += 1;
        }
        free
    }

    fn add(&mut self, path: &Path, name: String) {
        if self.files.len() >= MOST_ENTRIES {
            return;
        }
        let Ok(metadata) = fs::symlink_metadata(path) else { return };
        let kind = metadata.file_attributes();
        // A link could lead anywhere, and round in circles.
        if kind & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return;
        }
        self.files.insert(name.clone(), path.to_owned());
        if kind & FILE_ATTRIBUTE_DIRECTORY == 0 {
            self.listing += &format!("file {} {}\n", metadata.len(), pack(&name));
            return;
        }
        self.listing += &format!("folder 0 {}\n", pack(&name));
        let Ok(entries) = fs::read_dir(path).and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        else {
            return;
        };
        for entry in entries {
            self.add(&entry.path(), format!("{name}/{}", entry.file_name().to_string_lossy()));
        }
    }
}

/// The last part of a path, as .NET's Path.GetFileName gives it once the path's last `\`s are
/// taken off: nothing for a drive's root.
pub fn leaf(path: &OsStr) -> String {
    let letters: Vec<u16> = path.encode_wide().collect();
    let backslash = u16::from(b'\\');
    let end = letters.iter().rposition(|&letter| letter != backslash).map_or(0, |last| last + 1);
    let letters = &letters[..end];
    let start = letters.iter().rposition(|&letter| b"\\/:".map(u16::from).contains(&letter));
    let leaf = &letters[start.map_or(0, |at| at + 1)..];
    OsString::from_wide(leaf).to_string_lossy().into_owned()
}

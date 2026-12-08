//! Files and folders the host asks the person to choose, through the desktop's own chooser: GPUI's
//! path prompts, which are the XDG portal's on Linux and the shell's dialog on Windows.

use std::path::PathBuf;

/// A chooser the host wants open. The window opens it once per `id`, and answers
/// `UiAction::PathsChosen` with the same `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRequest {
    pub id: u64,
    pub kind: PathKind,
    /// The chooser's title, such as "Choose an ISO", where the desktop's chooser takes one (the
    /// portal's on Linux). `None` leaves GPUI's own, "Open File" or "Save File".
    pub title: Option<String>,
    /// The kinds of file it offers, the first shown first. Empty offers every file.
    pub filters: Vec<FileFilter>,
}

impl PathRequest {
    /// A chooser with GPUI's own title and every file offered.
    pub fn new(id: u64, kind: PathKind) -> Self {
        Self { id, kind, title: None, filters: Vec::new() }
    }
}

/// A kind of file a chooser offers: its name, such as "Disc images", and the endings of its files'
/// names, without the dot and in any case, as GTK's `add_suffix` takes them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    pub suffixes: Vec<String>,
}

impl FileFilter {
    pub fn new(name: &str, suffix: &str) -> Self {
        Self { name: name.to_owned(), suffixes: vec![suffix.to_owned()] }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathKind {
    /// Existing files, or folders with `folders`; several with `multiple`. `accept` labels the
    /// chooser's button where the desktop lets it ("Choose").
    Open { folders: bool, multiple: bool, accept: Option<String> },
    /// A new file's place, starting in `folder`, with `name` suggested.
    Save { folder: PathBuf, name: Option<String> },
}

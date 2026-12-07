//! Files and folders the host asks the person to choose, through the desktop's own chooser: GPUI's
//! path prompts, which are the XDG portal's on Linux and the shell's dialog on Windows.

use std::path::PathBuf;

/// A chooser the host wants open. The window opens it once per `id`, and answers
/// `UiAction::PathsChosen` with the same `id`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathRequest {
    pub id: u64,
    pub kind: PathKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PathKind {
    /// Existing files, or folders with `folders`; several with `multiple`. `accept` labels the
    /// chooser's button where the desktop lets it ("Choose").
    Open { folders: bool, multiple: bool, accept: Option<String> },
    /// A new file's place, starting in `folder`, with `name` suggested.
    Save { folder: PathBuf, name: Option<String> },
}

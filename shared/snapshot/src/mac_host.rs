//! The Mac host's snapshot rules. A stopped machine's snapshot is a folder of APFS clones of the files
//! that hold its state, the disk and the firmware variables, in `Snapshots/<id>/` inside the machine's
//! folder, and `Snapshots/index.json` lists them: each one's ID, name and when it was taken, the next
//! ID, and a snapshot being gone back to until that is done. Here are the index as it is kept, the
//! name and count rules and the folder names; the clones and the files stay with the host.
//!
//! Names follow the Linux host's, as a Mac snapshot is named by the person the same way, and the
//! count follows the Windows host's: a clone shares its blocks only until either side changes, so
//! each snapshot holds on to what the guest has written since, and a list of a few dozen is as many
//! as anyone reads.

use serde::{Deserialize, Serialize};

pub use crate::linux_host::{MAX_SNAPSHOT_NAME, NAME_TAKEN, checked_name, name_taken};
pub use crate::windows_host::{MOST, count_refusal};

/// The folder inside a machine's folder that holds its snapshots.
pub const FOLDER: &str = "Snapshots";
pub const INDEX: &str = "index.json";
/// Held while a snapshot is taken, gone back to or deleted, and while a start finishes a going back
/// that was cut short, so none of them sees another half done.
pub const LOCK: &str = "lock";
/// The clones in a snapshot's folder, named as the files a new machine has, whatever the machine's
/// own are called.
pub const DISK: &str = "disk.img";
pub const FIRMWARE_VARS: &str = "vars.fd";
/// A snapshot's folder while its clones are made, renamed to its ID once they all are.
pub const TAKING_SUFFIX: &str = ".taking";
/// Beside each of the machine's files, the snapshot's clone that goes in its place when going back.
pub const GOING_BACK_SUFFIX: &str = ".back";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    #[serde(default)]
    pub snapshots: Vec<Entry>,
    #[serde(default)]
    pub next_id: u64,
    /// The snapshot being gone back to, written once its clones are beside the machine's files and
    /// cleared once they are in place, so a crash between the renames is finished rather than left
    /// with a disk from one time and firmware from another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub going_back: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: u64,
    pub name: String,
    /// When it was taken, in seconds since 1970 in UTC.
    pub taken: u64,
}

/// The index from its file's text. A field it doesn't know is passed over, and one it lacks is empty.
pub fn read_index(text: &str) -> Result<Index, serde_json::Error> {
    serde_json::from_str(text)
}

/// A snapshot's folder's name inside [`FOLDER`].
pub fn folder_name(id: u64) -> String {
    id.to_string()
}

/// The machine's snapshots, oldest first; two taken in the same second in the order they were taken.
pub fn shown(index: &Index) -> Vec<Entry> {
    let mut shown = index.snapshots.clone();
    shown.sort_by_key(|entry| (entry.taken, entry.id));
    shown
}

/// Adds a snapshot called `name`, taken at `taken`, to the index of the machine called `machine`, and
/// says its ID; or the sentence that refuses it: a name that isn't one or that another snapshot has, or
/// a machine with [`MOST`] already. The name is kept trimmed.
pub fn add(index: &mut Index, machine: &str, name: &str, taken: u64) -> Result<u64, String> {
    let name = checked_name(name)?;
    if name_taken(name, index.snapshots.iter().map(|entry| entry.name.as_str())) {
        return Err(NAME_TAKEN.to_owned());
    }
    if let Some(refusal) = count_refusal(machine, index.snapshots.len()) {
        return Err(refusal);
    }
    // An index written by hand may name an ID at or past the next one; a new ID is never one in use.
    let id = index.snapshots.iter().map(|entry| entry.id + 1).fold(index.next_id, u64::max);
    index.snapshots.push(Entry { id, name: name.to_owned(), taken });
    index.next_id = id + 1;
    Ok(id)
}

/// Takes the snapshot `id` out of the index and gives it back, or none if the index has no such one.
pub fn remove(index: &mut Index, id: u64) -> Option<Entry> {
    let place = index.snapshots.iter().position(|entry| entry.id == id)?;
    Some(index.snapshots.remove(place))
}

/// Of `names`, what is in [`FOLDER`], what a crash left behind: a snapshot's folder the index doesn't
/// name (taken but never written in, or written out but not yet removed) and a folder whose clones were
/// still being made. The index, its lock and anything else are not counted.
pub fn leftovers<'a>(index: &Index, names: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let listed = |id: u64| index.snapshots.iter().any(|entry| entry.id == id);
    names
        .into_iter()
        .filter(|name| {
            let id = name.strip_suffix(TAKING_SUFFIX).unwrap_or(name);
            let numbered = !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
            numbered && (name.ends_with(TAKING_SUFFIX) || id.parse().is_ok_and(|id| !listed(id)))
        })
        .collect()
}

#[cfg(test)]
mod tests;

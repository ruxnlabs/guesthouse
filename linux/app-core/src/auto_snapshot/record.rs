//! What the machine's folder remembers of its automatic snapshot: which one it is, whether the start
//! that followed it has finished, and which changes a finished start has already seen through.

use crate::context::Context;
use crate::disk_image::whole::sync_folder;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::settings::write_json;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub const RECORD_FILE: &str = "auto-snapshot.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The tag of the snapshot taken before the last start that needed one. Empty if there is none.
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub name: String,
    /// A start has begun on that snapshot's disk and has not succeeded. While it is, the disk may
    /// already hold part of a change, so the snapshot is the last disk known to have worked and is
    /// not replaced.
    #[serde(default)]
    pub pending: bool,
    /// The changes ([`super::risks::Pending::signature`]) a successful start has already met. A start
    /// that meets only these takes no snapshot.
    #[serde(default)]
    pub covered: Vec<String>,
    /// The snapshot the disk was last put back to, for as long as nothing has written to the disk
    /// since. That snapshot already is this disk, so a start from it takes no automatic snapshot of
    /// its own, which would replace the one there is, and offers it instead if the start fails.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub back_to: Option<BackTo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackTo {
    pub tag: String,
    pub name: String,
    /// When the disk file was last written, in nanoseconds, as going back left it. Any start, and
    /// anything else that writes to the disk, changes it.
    pub written: u128,
}

/// When the disk file was last written, if it can be read.
pub fn disk_written(machine: &Machine) -> Option<u128> {
    let modified = fs::metadata(&machine.disk).and_then(|found| found.modified()).ok()?;
    modified.duration_since(std::time::UNIX_EPOCH).ok().map(|since| since.as_nanos())
}

fn file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(RECORD_FILE)
}

/// A missing or unreadable file reads as no record, which only means the next start that has a
/// change to make takes a snapshot.
pub fn read(context: &Context, machine: &Machine) -> Record {
    let text = fs::read_to_string(file(context, machine)).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or_default()
}

/// The same for whoever writes the record after, or deletes what it may name: one that is there and can't be
/// read is not one that says nothing.
pub(crate) fn read_known(context: &Context, machine: &Machine) -> Result<Record> {
    read_if_there(&file(context, machine)).map(Option::unwrap_or_default)
}

fn read_if_there<T: serde::de::DeserializeOwned>(file: &Path) -> Result<Option<T>> {
    let unread = |why: &dyn std::fmt::Display| Failure(format!("{} can't be read: {why}.", file.display()));
    let text = match fs::read_to_string(file) {
        Err(why) if why.kind() == ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|why| unread(&why))?,
    };
    serde_json::from_str(&text).map(Some).map_err(|why| unread(&why))
}

pub fn write(context: &Context, machine: &Machine, record: &Record) -> Result<()> {
    write_json(&file(context, machine), record)
}

/// The snapshot with this tag has gone, so there is nothing to go back to.
pub fn forget_tag(context: &Context, machine: &Machine, tag: &str) {
    let Ok(mut record) = read_known(context, machine) else { return };
    if record.tag == tag {
        record.tag.clear();
        record.name.clear();
        record.pending = false;
        let _ = write(context, machine, &record);
    }
    if record.back_to.as_ref().is_some_and(|back| back.tag == tag) {
        record.back_to = None;
        record.pending = false;
        let _ = write(context, machine, &record);
    }
}

/// The disk was made anew, as an install does, and the snapshot and the starts this told of went with
/// the old one.
pub fn forget(context: &Context, machine: &Machine) {
    let _ = fs::remove_file(file(context, machine));
}

/// Whether nothing has written to the disk since it was put back to a snapshot.
pub fn is_back(context: &Context, machine: &Machine) -> bool {
    let back = read(context, machine).back_to;
    back.is_some_and(|back| disk_written(machine) == Some(back.written))
}

/// Beside the record while something writes to the disk that has a snapshot of its own to put it back with. It
/// is on the drive for as long as that is not over, as going back itself changes the record.
const LENT_FILE: &str = "clean-refresh-record.json";

/// The record as it was, and whether the disk was what going back had put there.
#[derive(Debug, Serialize, Deserialize)]
struct Lent {
    known: Record,
    was_back: bool,
    /// The snapshot that all of the machine is back at, once it is. Nothing else says that: a snapshot that is
    /// not found can be one that nobody went back to.
    #[serde(default)]
    put_back: String,
}

fn lent_file(context: &Context, machine: &Machine) -> PathBuf {
    machine.folder(context).join(LENT_FILE)
}

/// Keeps what the record says of the disk, before that is written to and maybe put back.
pub fn lend(context: &Context, machine: &Machine) -> Result<()> {
    let known = read_known(context, machine)?;
    let lent = Lent { known, was_back: is_back(context, machine), put_back: String::new() };
    write_json(&lent_file(context, machine), &lent)
}

/// The same once the disk may have been written to, if nobody did it before: `tag` is what puts it back.
pub(crate) fn lend_if_not(context: &Context, machine: &Machine, tag: &str) -> Result<()> {
    if lent_file(context, machine).try_exists()? {
        return Ok(());
    }
    let mut known = read_known(context, machine)?;
    known.back_to = known.back_to.filter(|back| back.tag != tag);
    write_json(&lent_file(context, machine), &Lent { known, was_back: false, put_back: String::new() })
}

/// Whether the machine is back at the snapshot `tag` by [`note_put_back`].
pub(crate) fn is_put_back(context: &Context, machine: &Machine, tag: &str) -> Result<bool> {
    let lent: Option<Lent> = read_if_there(&lent_file(context, machine))?;
    Ok(!tag.is_empty() && lent.is_some_and(|lent| lent.put_back == tag))
}

/// The machine is back at the snapshot `tag`, which is on the drive before this says so. The snapshot is not
/// needed for that any more.
pub(crate) fn note_put_back(context: &Context, machine: &Machine, tag: &str) -> Result<()> {
    let file = lent_file(context, machine);
    let lent: Lent = read_if_there(&file)?.ok_or_else(|| Failure(format!("{} is gone.", file.display())))?;
    write_json(&file, &Lent { put_back: tag.to_owned(), ..lent })?;
    Ok(sync_folder(&machine.folder(context))?)
}

/// The disk file holds what it did at [`lend`] again, and so does the record. It can be said again.
pub fn given_back(context: &Context, machine: &Machine) -> Result<()> {
    let Some(Lent { mut known, was_back, .. }) = read_if_there(&lent_file(context, machine))? else {
        return Ok(());
    };
    if let (Some(back), Some(written)) = (known.back_to.as_mut(), disk_written(machine))
        && was_back
    {
        back.written = written;
    }
    if read_known(context, machine)? != known { write(context, machine, &known) } else { Ok(()) }
}

/// It is over, one way or the other.
pub(crate) fn end_lending(context: &Context, machine: &Machine) {
    let _ = fs::remove_file(lent_file(context, machine));
}

/// Runs `change`, which writes the disk file but leaves the disk the guest sees as it was, as taking
/// or deleting a snapshot does. A disk that was the snapshot it went back to before is it still after.
pub fn keeping_back_to<T>(context: &Context, machine: &Machine, change: impl FnOnce() -> T) -> T {
    let before = read(context, machine);
    let still = before.back_to.as_ref().is_some_and(|back| disk_written(machine) == Some(back.written));
    let changed = change();
    let mut after = read(context, machine);
    if still && let (Some(back), Some(written)) = (after.back_to.as_mut(), disk_written(machine)) {
        back.written = written;
        let _ = write(context, machine, &after);
    }
    changed
}

/// The disk went back to the snapshot `tag`. Whatever a start had begun on it is undone, and the
/// changes it had met are to be met again, but that snapshot is the way back to this disk, so the
/// automatic snapshot there is stays.
pub fn went_back(context: &Context, machine: &Machine, tag: &str, name: &str) {
    let Ok(mut record) = read_known(context, machine) else { return };
    record.pending = false;
    record.covered.clear();
    record.back_to =
        disk_written(machine).map(|written| BackTo { tag: tag.to_owned(), name: name.to_owned(), written });
    let _ = write(context, machine, &record);
}

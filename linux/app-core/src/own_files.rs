//! How this app knows a file it made. A name is not enough to delete one by: a user can have given a disk of
//! their own the same. So a large file gets a name nobody has and is noted, with which file it is, before
//! anything is written to it. What a crash leaves is found by that note, and deleted only if it is still that
//! file and no machine needs it.

use crate::context::Context;
use crate::cut;
use crate::disk_image::format::DiskFormat;
use crate::disk_image::hold::hold;
use crate::disk_image::whole::{is_plain_file, put_in_place, sync_folder};
use crate::disk_users::{self, But};
use crate::duplicate::disk_is_free;
use crate::failure::Result;
use crate::machine::{MACHINE_FILE, Machine, sorted_names};
use crate::machine_save::Held;
use crate::random::random_hex;
use crate::settings::with_suffix;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// Each file has a note of its own in the machine's folder, whose name has the same random word in it.
const NOTE_START: &str = "unfinished-";
const NOTE_END: &str = ".json";
const RANDOM_BYTES: usize = 4;
const PRIVATE: u32 = 0o600;

/// Which file it is, whatever its name, and how large it was.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileId {
    inode: u64,
    /// When it was made, in nanoseconds since 1970, where the drive knows that.
    born: Option<u64>,
    /// Its drive's number, which only counts where `born` is not known: btrfs has another after each boot.
    device: u64,
    size: u64,
}

impl FileId {
    /// The file `path` leads to.
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        Ok(Self::of_found(&fs::metadata(path)?))
    }

    fn of_found(found: &fs::Metadata) -> Self {
        let born = found.created().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok());
        let born = born.and_then(|since| u64::try_from(since.as_nanos()).ok());
        Self { inode: found.ino(), born, device: found.dev(), size: found.len() }
    }

    /// Whether `path` leads to this file, whatever was written to it since.
    pub(crate) fn is_at(&self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|found| self.is_same(&found))
    }

    /// The same for one nothing was to be written to: its size is what it was too.
    pub(crate) fn is_unchanged_at(&self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|found| self.is_same(&found) && self.size == found.size)
    }

    pub(crate) fn is_same(&self, other: &Self) -> bool {
        let drive = if self.born.is_some() { self.born == other.born } else { self.device == other.device };
        self.inode == other.inode && drive
    }
}

/// A file as it was when it was read: which one, and when it was last changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Stamp {
    file: FileId,
    changed: (i64, i64),
}

impl Stamp {
    pub(crate) fn of(path: &Path) -> io::Result<Self> {
        Ok(Self::of_found(&fs::metadata(path)?))
    }

    /// The same of an open one, whatever has its name by now.
    pub(crate) fn of_file(file: &File) -> io::Result<Self> {
        Ok(Self::of_found(&file.metadata()?))
    }

    fn of_found(found: &fs::Metadata) -> Self {
        Self { file: FileId::of_found(found), changed: (found.ctime(), found.ctime_nsec()) }
    }

    pub(crate) fn is_same(&self, other: &Self) -> bool {
        self.changed == other.changed && self.file.is_same(&other.file) && self.file.size == other.file.size
    }

    pub(crate) fn is_at(&self, path: &Path) -> bool {
        Self::of(path).is_ok_and(|now| self.is_same(&now))
    }
}

/// A file of this app's by the name it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownFile {
    pub(crate) path: PathBuf,
    pub(crate) id: FileId,
}

impl KnownFile {
    /// Deletes it, if that name still has it.
    pub(crate) fn remove(&self) {
        if is_plain_file(&self.path) && self.id.is_at(&self.path) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// A file that is being written, and the note of it: a line with its path, before it is made, and one with
/// which file it is, before anything is written to it. The note is only ever added to, so no other file is
/// needed for that, and none that has its name is written over.
#[derive(Debug)]
pub(crate) struct Unfinished {
    pub(crate) file: KnownFile,
    note: PathBuf,
}

impl Unfinished {
    /// The file has its own name now. Told late or never, it costs a look: nothing has the noted name.
    pub(crate) fn end(&self) {
        let _ = fs::remove_file(&self.note);
    }

    /// Notes that the file is to be called `name`, before it is, for a machine whose settings are held. It is
    /// not wanted until they have it, and a crash before that leaves it by this name. Any save of the settings
    /// makes them another file, so from then on this says nothing any more: a disk that its user has had
    /// since is never taken for that leftover.
    pub(crate) fn is_to_be(&self, name: &Path, settings: &Path) -> Result<()> {
        cut::io()?;
        let to_be = ToBe { name: name.to_owned(), settings: Stamp::of(settings)? };
        let mut note = OpenOptions::new().append(true).open(&self.note)?;
        writeln!(note, "{}", serde_json::to_string(&to_be).map_err(io::Error::from)?)?;
        Ok(note.sync_all()?)
    }

    /// Gives a file that is whole the name `to`, in place of any there is.
    pub(crate) fn take_place(self, to: &Path) -> Result<()> {
        let done = cut::io().and_then(|()| put_in_place(&self.file.path, to));
        if done.is_ok() {
            self.end()
        } else {
            self.give_up()
        }
        Ok(done?)
    }

    /// Deletes a file that will not be finished.
    pub(crate) fn give_up(&self) {
        self.file.remove();
        self.end();
    }
}

/// Makes a new, empty file beside `file` for what is to become it, with a name nobody has that ends in
/// `suffix`, and notes it for [`remove_unfinished`].
pub(crate) fn begin(context: &Context, machine: &Machine, file: &Path, suffix: &str) -> Result<Unfinished> {
    let word = random_hex::<RANDOM_BYTES>();
    let path = with_suffix(file, &format!(".{word}{suffix}"));
    let folder = machine.folder(context);
    let note = folder.join(format!("{NOTE_START}{word}{NOTE_END}"));
    let new = |path: &Path| OpenOptions::new().write(true).create_new(true).mode(PRIVATE).open(path);
    let first = serde_json::to_string(&path).map_err(io::Error::from)?;
    let mut noting = new(&note)?;
    // Recovery cannot recognise a note whose first line did not fit. No file depends on it yet.
    writeln!(noting, "{first}").inspect_err(|_| {
        let _ = fs::remove_file(&note);
    })?;
    let mut make = || -> io::Result<FileId> {
        noting.sync_all()?;
        sync_folder(&folder)?;
        cut::io()?;
        new(&path)?;
        cut::io()?;
        let id = FileId::of(&path)?;
        writeln!(noting, "{}", serde_json::to_string(&id)?)?;
        noting.sync_all()?;
        Ok(id)
    };
    // If that fails, nothing but an empty file is there, which the next look takes away.
    let id = make()?;
    Ok(Unfinished { file: KnownFile { path, id }, note })
}

/// Has `fill` write a new file whole beside `to`, for [`Unfinished::take_place`].
pub(crate) fn write_beside(
    context: &Context,
    machine: &Machine,
    to: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<Unfinished> {
    let new = begin(context, machine, to, ".new")?;
    let done = fill(&new.file.path).and_then(|()| {
        cut::io()?;
        Ok(File::open(&new.file.path)?.sync_all()?)
    });
    done.inspect_err(|_| new.give_up())?;
    Ok(new)
}

/// Has `fill` write a new file whole, which then takes the name `to` in one step, in place of any there is. A
/// crash leaves the old one or the new one.
pub(crate) fn replace(
    context: &Context,
    machine: &Machine,
    to: &Path,
    fill: impl FnOnce(&Path) -> Result<()>,
) -> Result<()> {
    write_beside(context, machine, to, fill)?.take_place(to)
}

/// The name a file gets in the settings of its machine, and which file those were before that.
#[derive(Debug, Serialize, Deserialize)]
struct ToBe {
    name: PathBuf,
    settings: Stamp,
}

/// What a note says, as far as it was written.
struct Noted {
    note: PathBuf,
    path: PathBuf,
    id: Option<FileId>,
    /// By [`Unfinished::is_to_be`].
    to_be: Option<PathBuf>,
    /// Nobody has saved the settings since that was noted.
    is_nobodys: bool,
}

impl Noted {
    fn is_of(&self, file: &Path) -> bool {
        self.path == file
            || self.to_be.as_deref() == Some(file)
            || self.id.as_ref().is_some_and(|id| id.is_at(file))
    }
}

/// The notes in a machine's folder.
fn noted(folder: &Path) -> Vec<Noted> {
    let settings = folder.join(MACHINE_FILE);
    let read = |name: String| {
        let word = name.strip_prefix(NOTE_START)?.strip_suffix(NOTE_END)?;
        let text = fs::read_to_string(folder.join(&name)).ok()?;
        // Not one of ours without a whole first line.
        let (path, rest) = text.split_once('\n')?;
        let path: PathBuf = serde_json::from_str(path).ok()?;
        let mut rest = rest.lines();
        let of_it = path.file_name()?.to_str()?.contains(&format!(".{word}."));
        of_it.then(|| {
            let id = rest.next().and_then(|id| serde_json::from_str(id).ok());
            let to_be: Option<ToBe> = rest.next().and_then(|to_be| serde_json::from_str(to_be).ok());
            let is_nobodys = to_be.as_ref().is_some_and(|to_be| to_be.settings.is_at(&settings));
            Noted { note: folder.join(&name), path, id, to_be: to_be.map(|to_be| to_be.name), is_nobodys }
        })
    };
    sorted_names(folder).into_iter().filter_map(read).collect()
}

/// Whether this file is one that some machine's task or change is at work on, or was when it was cut short.
/// Nobody else may have it: it gets another name, or goes.
pub(crate) fn is_unfinished(context: &Context, file: &Path) -> bool {
    let machines = &context.paths.machines;
    sorted_names(machines).iter().any(|id| noted(&machines.join(id)).iter().any(|noted| noted.is_of(file)))
}

/// Takes away any note of this file, before the machine lets go of it: from then on it is its user's.
pub(crate) fn let_go(context: &Context, machine: &Machine, file: &Path) -> Result<()> {
    let of_it = |noted: &Noted| noted.is_of(file);
    noted(&machine.folder(context))
        .iter()
        .filter(|noted| of_it(noted))
        .try_for_each(|noted| Ok(fs::remove_file(&noted.note)?))
}

/// The notes themselves, which no copy of the machine and no export has a use for.
pub(crate) fn notes(context: &Context, machine: &Machine) -> Vec<PathBuf> {
    noted(&machine.folder(context)).into_iter().map(|noted| noted.note).collect()
}

/// Deletes the files a crash left, each of which can be as large as the disk. Whoever is at work on one has
/// the machine's disk or the file itself, and then they stay noted.
pub(crate) fn remove_unfinished(context: &Context, machine: &Machine) -> Result<()> {
    // Between its name and the settings that have it a disk is only told from a leftover with them held.
    let is_to_be = noted(&machine.folder(context)).iter().any(|noted| noted.to_be.is_some());
    let held = is_to_be.then(|| Held::of(context, &machine.which())).transpose()?;
    remove_unfinished_of(context, held.as_ref().map_or(machine, |held| &held.machine))
}

/// The same for whoever holds the machine's settings, which are `machine`.
pub(crate) fn remove_unfinished_of(context: &Context, machine: &Machine) -> Result<()> {
    for Noted { note, path, id, to_be, is_nobodys } in noted(&machine.folder(context)) {
        if let (Some(name), Some(id), true) = (&to_be, &id, is_nobodys)
            && is_plain_file(name)
            && id.is_at(name)
        {
            let held = hold(name);
            if held.is_err() || disk_users::check_file(context, name, But::Nobody).is_err() {
                continue;
            }
            fs::remove_file(name)?;
        }
        if is_plain_file(&path) {
            let free = disk_is_free(&machine.disk, DiskFormat::of_main(machine));
            let held = hold(&path);
            if !free || held.is_err() || disk_users::check_file(context, &path, But::Nobody).is_err() {
                continue;
            }
            // Asked once it is held. One that was made and not noted is empty.
            let is_empty = || fs::metadata(&path).is_ok_and(|found| found.len() == 0);
            if id.map_or_else(is_empty, |id| id.is_at(&path)) {
                fs::remove_file(&path)?;
            }
        }
        fs::remove_file(note)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::failure::Failure;
    use crate::snapshots::raw::tests::native;
    use crate::testing::{Scratch, scratch_context};

    #[test]
    fn a_path_that_cannot_be_recorded_leaves_no_empty_note() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let folder = machine.folder(&context);
        let before = sorted_names(&folder);
        let file = folder.join(OsStr::from_bytes(b"disk-\xff"));
        begin(&context, &machine, &file, ".new").unwrap_err();
        assert_eq!(sorted_names(&folder), before);
    }

    #[test]
    fn a_file_takes_the_old_ones_place_only_once_it_is_whole_and_a_cut_leaves_nothing_for_long() {
        let scratch = Scratch::new();
        let context = scratch_context(&scratch);
        let machine = native(&context);
        let (folder, file) = (machine.folder(&context), machine.folder(&context).join("notes.txt"));
        fs::write(&file, "old").unwrap();
        // Somebody's, by names this app once used.
        let theirs = ["notes.txt.new", "unfinished.json", "unfinished-0badcafe.json"];
        for name in theirs {
            fs::write(folder.join(name), "somebody's").unwrap();
        }
        let before = sorted_names(&folder);
        let write = |path: &Path| Ok(fs::write(path, "new")?);
        let mut cuts = 0;
        while cut::run_cut_at(cuts, || replace(&context, &machine, &file, write).unwrap()).is_none() {
            // The last cut is after rename, before the directory sync.
            assert_eq!(
                fs::read_to_string(&file).unwrap(),
                if cuts == 4 { "new" } else { "old" },
                "cut at {cuts}"
            );
            remove_unfinished(&context, &machine).unwrap();
            assert_eq!(sorted_names(&folder), before, "cut at {cuts}");
            cuts += 1;
        }
        assert!(cuts == 5 && fs::read_to_string(&file).unwrap() == "new");
        replace(&context, &machine, &file, |_| Err(Failure::new("no"))).unwrap_err();
        assert_eq!(sorted_names(&folder), before);
        for name in theirs {
            assert_eq!(fs::read_to_string(folder.join(name)).unwrap(), "somebody's");
        }
    }
}

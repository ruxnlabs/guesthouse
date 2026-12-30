//! The copy of a whole folder, whose files and folders follow each other in one `tar` stream
//! ([`pax`](guesthouse_guest_exec::pax)). It goes in the same DATA, for the same credit, as one file does.
//!
//! What the system does is behind the traits here, each of which is an open folder and what can be done with
//! one name in it. No path is ever opened, and no link followed: [`place_dir`](super::place_dir) sees to that
//! on Windows. All else is here, so it is tested on any system.
//!
//! A folder that comes in is made under a name that nobody can guess, and gets its own in one step once it is
//! whole. A copy that ends before that removes it again. If its worker is ended, another one does.

use super::copy::{CopyOutcome, Failure, Refusal, Talk, take_file};
use super::listing::{Kind, Listed};
use guesthouse_guest_exec::pax::{
    MAX_DIR_DEPTH, PaxEntryHandler, PaxError, PaxLimits, PaxStats, PaxUnpacker, PaxWriter,
};
use guesthouse_guest_exec::{CpFailureKind, FrameType, MAX_PAYLOAD_LEN};
use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{self, ErrorKind, Read, Write};
use std::thread;
use std::time::Duration;

/// How often something unfinished is tried to be removed, as a virus scanner can have it open for a moment.
pub const REMOVE_TRIES: u32 = 20;
pub const REMOVE_PAUSE: Duration = Duration::from_millis(50);

/// Windows has no such bits, so these are what most files and folders have elsewhere.
const FOLDER_MODE: u32 = 0o755;
const FILE_MODE: u32 = 0o644;

/// Windows takes `a` and `A` for the same name, so no two entries may differ in only that.
fn limits() -> PaxLimits {
    PaxLimits::default().with_case_insensitive(true)
}

/// An open folder.
pub trait Folder: Sized {
    /// What is in it, in any order, and no more than `most`.
    fn list(&self, most: usize) -> io::Result<Vec<Listed>>;

    /// Opens a folder in it. If that turns out to be something else, it says so.
    fn open_folder(&self, name: &str) -> io::Result<(Kind, Self)>;
}

/// A folder that is copied out of the guest.
pub trait DirSource: Folder {
    type File: Read;

    /// Opens a file in it, with its length. If it turns out to be something else, it says so.
    fn open_file(&self, name: &str) -> io::Result<(Kind, u64, Self::File)>;
}

/// The folder that isn't whole yet, or one in it.
pub trait Unfinished: Folder {
    type File: Write;

    /// Makes a folder. It is an error if anything has that name.
    fn make_folder(&self, name: &str) -> io::Result<Self>;

    /// Makes a file. It is an error if anything has that name.
    fn make_file(&self, name: &str) -> io::Result<Self::File>;

    /// Has the disk take the file, and closes it.
    fn keep(file: Self::File) -> io::Result<()>;

    /// Opens whatever has that name, a link itself too, so that it can be removed.
    fn open_to_remove(&self, name: &str) -> io::Result<(Kind, Self)>;

    /// Has this file or empty folder be gone once it is closed.
    fn remove(&self) -> io::Result<()>;
}

/// The folder that isn't whole yet, together with its place.
pub trait DirTarget {
    type Folder: Unfinished;

    fn folder(&self) -> &Self::Folder;

    /// Gives it its place in one step, if there is nothing. `goes_on` is asked at the last moment before that,
    /// and `false` is that it didn't. Nothing in the folder is open any more.
    fn finish(&mut self, goes_on: impl Fn() -> bool) -> Result<bool, Refusal>;
}

/// Gathers what is written to frames of the biggest size, and sends each as there is credit for it.
struct Outgoing<'a, S> {
    talk: &'a Talk,
    say: S,
    gathered: Vec<u8>,
    /// Why the last write failed, as an [`io::Error`] can't say it.
    failure: &'a RefCell<Option<Failure>>,
}

impl<S: FnMut(FrameType, &[u8]) -> bool> Outgoing<'_, S> {
    fn send(&mut self) -> Result<(), Failure> {
        let mut left = &self.gathered[..];
        while !left.is_empty() {
            let (now, later) = left.split_at(self.talk.take_credit(left.len())?);
            if !(self.say)(FrameType::Data, now) {
                return Err(Failure::Unheard);
            }
            left = later;
        }
        self.gathered.clear();
        Ok(())
    }
}

impl<S: FnMut(FrameType, &[u8]) -> bool> Write for Outgoing<'_, S> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let taken = bytes.len().min(MAX_PAYLOAD_LEN - self.gathered.len());
        self.gathered.extend_from_slice(&bytes[..taken]);
        if self.gathered.len() == MAX_PAYLOAD_LEN {
            self.flush()?;
        }
        Ok(taken)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.send().map_err(|failure| {
            *self.failure.borrow_mut() = Some(failure);
            io::Error::other("the copy is over")
        })
    }
}

/// Sends all that is in the folder by `say`, as the credit for it comes. `path` is the folder's own, as it was
/// given, and only said of a link that is in the way.
///
/// The folder itself has no entry, so an empty one is only the end of an archive.
pub fn send_dir(
    talk: &Talk,
    source: &impl DirSource,
    path: &str,
    say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<CopyOutcome, Failure> {
    send_dir_within(limits(), talk, source, path, say)
}

fn send_dir_within(
    limits: PaxLimits,
    talk: &Talk,
    source: &impl DirSource,
    path: &str,
    say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<CopyOutcome, Failure> {
    let failure = RefCell::new(None);
    let out = Outgoing { talk, say, gathered: Vec::with_capacity(MAX_PAYLOAD_LEN), failure: &failure };
    let packing = Packing { talk, writer: PaxWriter::new(out, limits), limits, path, waiting: 0 };
    let packed = packing.pack(source);
    packed.map(outcome).map_err(|stopped| match (failure.take(), stopped) {
        (Some(failure), _) | (None, Stopped::By(failure)) => failure,
        (None, Stopped::Archive(error)) => {
            refusal_for_pax(Some("the source can't be copied: "), &error).into()
        }
    })
}

fn refusal_for_pax(prefix: Option<&str>, error: &PaxError) -> Refusal {
    let message = match prefix {
        Some(head) => format!("{head}{error}"),
        None => error.to_string(),
    };
    let refusal = Refusal::new(message);
    match error {
        PaxError::SizeLimitExceeded { .. }
        | PaxError::PaxHeaderLimitExceeded { .. }
        | PaxError::PathTableLimitExceeded { .. } => refusal.with_kind(CpFailureKind::ByteLimit),
        PaxError::EntryLimitExceeded { .. } => refusal.with_kind(CpFailureKind::EntryLimit),
        PaxError::UnsafePath(_) | PaxError::HiddenPath(_) | PaxError::UnsupportedEntryType(_) => {
            refusal.with_kind(CpFailureKind::PolicyDenied)
        }
        _ => refusal,
    }
}

fn outcome(PaxStats { files, bytes, .. }: PaxStats) -> CopyOutcome {
    CopyOutcome { files, bytes }
}

enum Stopped {
    By(Failure),
    /// The archive takes no such entry, or what it was to be written to failed.
    Archive(PaxError),
}

impl From<Failure> for Stopped {
    fn from(failure: Failure) -> Self {
        Self::By(failure)
    }
}

impl From<Refusal> for Stopped {
    fn from(refusal: Refusal) -> Self {
        Self::By(refusal.into())
    }
}

impl From<PaxError> for Stopped {
    fn from(error: PaxError) -> Self {
        Self::Archive(error)
    }
}

struct Packing<'a, W: Write> {
    talk: &'a Talk,
    writer: PaxWriter<W>,
    limits: PaxLimits,
    path: &'a str,
    /// How many entries were listed and not dealt with yet.
    waiting: u64,
}

/// An open folder on the way down, `None` for the source itself, which isn't this one's to close.
struct Level<F> {
    folder: Option<F>,
    /// How much of the path below the source is this folder's.
    below: usize,
    left: std::vec::IntoIter<Listed>,
}

impl<W: Write> Packing<'_, W> {
    fn pack<S: DirSource>(mut self, source: &S) -> Result<PaxStats, Stopped> {
        let (mut below, mut piece) = (String::new(), vec![0; MAX_PAYLOAD_LEN]);
        let mut levels = vec![Level { folder: None, below: 0, left: self.list(source)? }];
        while let Some(level) = levels.last_mut() {
            self.talk.goes_on()?;
            let Some(Listed { name, kind }) = level.left.next() else {
                levels.pop();
                continue;
            };
            self.waiting -= 1;
            let name = name.ok_or_else(|| Refusal::new("a name in the source is no Unicode"))?;
            below.truncate(level.below);
            if !below.is_empty() {
                below.push('/');
            }
            below.push_str(&name);
            let within = level.folder.as_ref().unwrap_or(source);
            match kind {
                Kind::Folder => {
                    let (kind, folder) = within.open_folder(&name).map_err(not_opened)?;
                    self.only(Kind::Folder, kind, &below)?;
                    self.writer.write_dir(&below, FOLDER_MODE)?;
                    let left = self.list(&folder)?;
                    levels.push(Level { folder: Some(folder), below: below.len(), left });
                }
                Kind::File => {
                    let (kind, length, file) = within.open_file(&name).map_err(not_opened)?;
                    self.only(Kind::File, kind, &below)?;
                    self.writer.begin_file(&below, length, FILE_MODE)?;
                    self.pack_file(file, length, &mut piece)?;
                }
                other => self.only(Kind::File, other, &below)?,
            }
        }
        Ok(self.writer.finish()?.1)
    }

    /// In the order of the names, so that the same folder always makes the same archive.
    fn list(&mut self, folder: &impl Folder) -> Result<std::vec::IntoIter<Listed>, Stopped> {
        let max_entries = self.limits.max_entries;
        let room = max_entries.saturating_sub(self.writer.stats().entries() + self.waiting);
        // One more tells that there are too many, and no more than that are ever held.
        let most = usize::try_from(room).unwrap_or(usize::MAX).saturating_add(1);
        let listed = folder.list(most);
        let mut listed =
            listed.map_err(|error| Refusal::new(format!("a folder of the source can't be read: {error}")))?;
        if listed.len() as u64 > room {
            return Err(PaxError::EntryLimitExceeded { max_entries }.into());
        }
        self.waiting += listed.len() as u64;
        listed.sort_unstable_by(|one, other| one.name.cmp(&other.name));
        Ok(listed.into_iter())
    }

    fn only(&self, wanted: Kind, found: Kind, below: &str) -> Result<(), Refusal> {
        match found {
            found if found == wanted => Ok(()),
            Kind::Link => {
                let folder = self.path.trim_end_matches(['/', '\\']);
                let path = format!(r"{folder}\{}", below.replace('/', r"\"));
                Err(Refusal::link("something in the source", &path).with_kind(CpFailureKind::PolicyDenied))
            }
            Kind::Special => {
                Err(Refusal::new("a device is in the source, and only files and folders are copied")
                    .with_kind(CpFailureKind::PolicyDenied))
            }
            Kind::File | Kind::Folder => Err(Refusal::new("the source changed while it was copied")),
        }
    }

    /// The archive says a file's length before the file, so it can't be another one by the end.
    fn pack_file(&mut self, mut file: impl Read, length: u64, piece: &mut [u8]) -> Result<(), Stopped> {
        let changed = |how| Failure::Broken(format!("a file of the source {how} while it was copied"));
        let mut left = length;
        while left > 0 {
            self.talk.goes_on()?;
            let most = usize::try_from(left).unwrap_or(usize::MAX).min(piece.len());
            let read = read_some(&mut file, &mut piece[..most])?;
            if read == 0 {
                return Err(changed("got shorter").into());
            }
            self.writer.write_file_chunk(&piece[..read])?;
            left -= read as u64;
        }
        if read_some(&mut file, &mut piece[..1])? > 0 {
            return Err(changed("got longer").into());
        }
        Ok(self.writer.end_file()?)
    }
}

fn not_opened(error: io::Error) -> Refusal {
    Refusal::new(format!("something in the source can't be opened: {error}"))
}

fn read_some(file: &mut impl Read, piece: &mut [u8]) -> Result<usize, Failure> {
    loop {
        match file.read(piece) {
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            read => {
                return read.map_err(|error| Failure::Broken(format!("source can't be read on: {error}")));
            }
        }
    }
}

/// Takes the whole folder, and gives the agent credit by `say` for each piece that was dealt with. It is in its
/// place after this, or nothing of it is left.
pub fn take_dir(
    talk: &Talk,
    target: impl DirTarget,
    say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<CopyOutcome, Failure> {
    take_dir_within(limits(), talk, target, say)
}

fn take_dir_within(
    limits: PaxLimits,
    talk: &Talk,
    target: impl DirTarget,
    say: impl FnMut(FrameType, &[u8]) -> bool,
) -> Result<CopyOutcome, Failure> {
    let refused = |error: PaxError| Failure::from(refusal_for_pax(None, &error));
    let mut unpacker = PaxUnpacker::new(Staged::new(target), limits);
    let mut stopped = None;
    let unpack = |piece: &[u8]| {
        unpacker.feed(piece).map_err(|error| {
            stopped = Some(error);
            io::Error::other("the archive can't be unpacked")
        })
    };
    let taken = take_file(talk, unpack, say);
    if let Some(error) = stopped {
        return Err(refused(error));
    }
    taken?;
    let (mut staged, stats) = unpacker.finish().map_err(refused)?;
    talk.goes_on()?;
    if staged.finish(|| talk.goes_on().is_ok())? { Ok(outcome(stats)) } else { Err(talk.why_over()) }
}

/// A folder that isn't whole yet. Dropped, all of it is removed.
struct Staged<T: DirTarget> {
    target: T,
    file: Option<<T::Folder as Unfinished>::File>,
    /// The folder that the last entry was in and those above it, from the top, with their names.
    open: Vec<(String, T::Folder)>,
    /// The paths of all folders that were made. Another that is there already has a name that Windows takes
    /// for the same, or is somebody else's.
    made: HashSet<String>,
    is_placed: bool,
}

impl<T: DirTarget> Staged<T> {
    fn new(target: T) -> Self {
        Self { target, file: None, open: Vec::new(), made: HashSet::new(), is_placed: false }
    }

    /// Opens the folder of that path, and makes what of it isn't there yet.
    fn go_to(&mut self, names: &[&str]) -> Result<(), PaxError> {
        let same = self.open.iter().zip(names).take_while(|((open, _), name)| open == *name).count();
        self.open.truncate(same);
        for (at, name) in names.iter().enumerate().skip(same) {
            let path = names[..=at].join("/");
            let within = self.open.last().map_or(self.target.folder(), |(_, folder)| folder);
            let folder = if self.made.contains(&path) {
                match within.open_folder(name).map_err(not_written)? {
                    (Kind::Folder, folder) => folder,
                    _ => return Err(PaxError::Io("a folder was replaced while it was copied".to_owned())),
                }
            } else {
                let folder = within.make_folder(name).map_err(not_made)?;
                self.made.insert(path);
                folder
            };
            self.open.push(((*name).to_owned(), folder));
        }
        Ok(())
    }

    fn finish(&mut self, goes_on: impl Fn() -> bool) -> Result<bool, Refusal> {
        self.close();
        self.is_placed = self.target.finish(goes_on)?;
        Ok(self.is_placed)
    }

    /// No folder gets another name or is removed while something in it is open.
    fn close(&mut self) {
        self.file = None;
        self.open.clear();
    }
}

fn not_written(error: io::Error) -> PaxError {
    PaxError::Io(format!("destination can't be written: {error}"))
}

fn not_made(error: io::Error) -> PaxError {
    if error.kind() == ErrorKind::AlreadyExists {
        return PaxError::DuplicatePath("Windows takes two names in a folder for the same".to_owned());
    }
    not_written(error)
}

impl<T: DirTarget> PaxEntryHandler for Staged<T> {
    fn on_dir(&mut self, components: &[&str], _mode: u32) -> Result<(), PaxError> {
        self.go_to(components)
    }

    fn begin_file(&mut self, components: &[&str], _size: u64, _mode: u32) -> Result<(), PaxError> {
        let (name, folders) =
            components.split_last().ok_or_else(|| PaxError::UnsafePath("the path is empty".to_owned()))?;
        self.go_to(folders)?;
        let within = self.open.last().map_or(self.target.folder(), |(_, folder)| folder);
        self.file = Some(within.make_file(name).map_err(not_made)?);
        Ok(())
    }

    fn write_file_chunk(&mut self, bytes: &[u8]) -> Result<(), PaxError> {
        let file = self.file.as_mut().ok_or_else(no_file)?;
        file.write_all(bytes).map_err(not_written)
    }

    fn end_file(&mut self) -> Result<(), PaxError> {
        T::Folder::keep(self.file.take().ok_or_else(no_file)?).map_err(not_written)
    }
}

fn no_file() -> PaxError {
    PaxError::Malformed("there is no file to write to".to_owned())
}

impl<T: DirTarget> Drop for Staged<T> {
    fn drop(&mut self) {
        if self.is_placed {
            return;
        }
        self.close();
        // If it can't be, the agent has another worker try it.
        for _ in 1..REMOVE_TRIES {
            if remove_all(self.target.folder()).is_ok() {
                return;
            }
            thread::sleep(REMOVE_PAUSE);
        }
        let _ = remove_all(self.target.folder());
    }
}

/// Removes an unfinished folder with all that is in it, the lowest first. A link in it is none of ours, so it
/// stays, and the folder with it.
pub fn remove_all(folder: &impl Unfinished) -> io::Result<()> {
    empty(folder, 0)?;
    folder.remove()
}

fn empty(folder: &impl Unfinished, depth: usize) -> io::Result<()> {
    if depth > MAX_DIR_DEPTH {
        return Err(io::Error::other("it is deeper than any that is copied"));
    }
    for Listed { name, .. } in folder.list(usize::MAX)? {
        let name = name.ok_or_else(|| io::Error::other("a name in it is no Unicode"))?;
        let (kind, found) = match folder.open_to_remove(&name) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            opened => opened?,
        };
        match kind {
            Kind::File => {}
            Kind::Folder => empty(&found, depth + 1)?,
            Kind::Link | Kind::Special => return Err(io::Error::other("something in it is none of ours")),
        }
        found.remove()?;
    }
    Ok(())
}

// On Windows the same is tested with its own calls.
#[cfg(all(test, unix))]
#[path = "dir_copy_tests.rs"]
mod tests;

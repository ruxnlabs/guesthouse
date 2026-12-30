//! Whole folders, with the system's own files in place of Windows'. As on Windows, a folder takes no two names
//! that differ only in their case.

use super::*;
use guesthouse_guest_exec::pax::{TAR_BLOCK_SIZE, encode_entry_headers};
use guesthouse_guest_exec::{CreditPayload, Frame, INITIAL_CREDIT};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::os::unix::fs::{FileTypeExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

const TEMPORARY: &str = ".gh-cp-0123.tmp";
/// The smallest window that a stream can start with.
const LEAST_WINDOW: u32 = MAX_PAYLOAD_LEN as u32;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("gh-dir-copy-{}-{number}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn names(&self) -> Vec<String> {
        tree(&self.0).into_keys().filter(|path| !path.contains('/')).collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// All that is below, with what the files hold.
fn tree(folder: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![folder.to_owned()];
    while let Some(next) = left.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let name = path.strip_prefix(folder).unwrap().to_str().unwrap().to_owned();
            let kind = fs::symlink_metadata(&path).unwrap();
            found.insert(name, kind.is_file().then(|| fs::read(&path).unwrap()));
            if kind.is_dir() {
                left.push(path);
            }
        }
    }
    found
}

/// What a disk does wrong.
#[derive(Default)]
struct Disk {
    /// How many more times nothing can be removed, as somebody has it open.
    busy: AtomicU32,
    is_full: bool,
}

/// Something that is open. How many hold the disk is how many are.
struct Held {
    path: PathBuf,
    disk: Arc<Disk>,
}

impl Held {
    fn new(path: PathBuf) -> Self {
        Self { path, disk: Arc::default() }
    }

    fn at(&self, name: &str) -> Self {
        Self { path: self.path.join(name), disk: self.disk.clone() }
    }

    fn is_free(&self, name: &str) -> io::Result<()> {
        let is_same = |other: io::Result<fs::DirEntry>| {
            other.unwrap().file_name().to_str().unwrap().to_lowercase() == name.to_lowercase()
        };
        let is_taken = fs::read_dir(&self.path)?.any(is_same);
        if is_taken { Err(ErrorKind::AlreadyExists.into()) } else { Ok(()) }
    }
}

fn kind_of(path: &Path) -> io::Result<Kind> {
    let kind = fs::symlink_metadata(path)?.file_type();
    Ok(match kind {
        link if link.is_symlink() => Kind::Link,
        folder if folder.is_dir() => Kind::Folder,
        file if file.is_file() => Kind::File,
        _ => Kind::Special,
    })
}

struct HeldFile {
    file: File,
    disk: Arc<Disk>,
}

impl Write for HeldFile {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.disk.is_full { Err(io::Error::other("the disk is full")) } else { self.file.write(bytes) }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Folder for Held {
    fn list(&self, most: usize) -> io::Result<Vec<Listed>> {
        let entries = fs::read_dir(&self.path)?.take(most).map(|entry| {
            let entry = entry?;
            Ok(Listed { name: entry.file_name().into_string().ok(), kind: kind_of(&entry.path())? })
        });
        entries.collect()
    }

    fn open_folder(&self, name: &str) -> io::Result<(Kind, Self)> {
        let folder = self.at(name);
        Ok((kind_of(&folder.path)?, folder))
    }
}

impl DirSource for Held {
    type File = File;

    fn open_file(&self, name: &str) -> io::Result<(Kind, u64, File)> {
        let file = File::open(self.path.join(name))?;
        Ok((kind_of(&self.path.join(name))?, file.metadata()?.len(), file))
    }
}

impl Unfinished for Held {
    type File = HeldFile;

    fn make_folder(&self, name: &str) -> io::Result<Self> {
        self.is_free(name)?;
        let folder = self.at(name);
        fs::create_dir(&folder.path)?;
        Ok(folder)
    }

    fn make_file(&self, name: &str) -> io::Result<HeldFile> {
        self.is_free(name)?;
        Ok(HeldFile { file: File::create_new(self.path.join(name))?, disk: self.disk.clone() })
    }

    fn keep(file: HeldFile) -> io::Result<()> {
        file.file.sync_all()
    }

    fn open_to_remove(&self, name: &str) -> io::Result<(Kind, Self)> {
        self.open_folder(name)
    }

    fn remove(&self) -> io::Result<()> {
        if self.disk.busy.try_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(1)).is_ok()
        {
            return Err(io::Error::other("somebody has it open"));
        }
        if self.path.is_dir() { fs::remove_dir(&self.path) } else { fs::remove_file(&self.path) }
    }
}

struct Target {
    folder: Held,
    place: PathBuf,
    /// What somebody else does right before the folder gets its place.
    before: fn(&Path),
}

impl Target {
    fn new(scratch: &Scratch, name: &str) -> Self {
        Self::on(Disk::default(), scratch, name)
    }

    fn on(disk: Disk, scratch: &Scratch, name: &str) -> Self {
        let folder = Held { path: scratch.path(TEMPORARY), disk: Arc::new(disk) };
        fs::create_dir(&folder.path).unwrap();
        Self { folder, place: scratch.path(name), before: |_| {} }
    }
}

impl DirTarget for Target {
    type Folder = Held;

    fn folder(&self) -> &Held {
        &self.folder
    }

    fn finish(&mut self, goes_on: impl Fn() -> bool) -> Result<bool, Refusal> {
        assert_eq!(Arc::strong_count(&self.folder.disk), 1, "something in the folder is still open");
        (self.before)(&self.place);
        if kind_of(&self.place).is_ok() {
            return Err(Refusal::new("destination already exists"));
        }
        if !goes_on() {
            return Ok(false);
        }
        fs::rename(&self.folder.path, &self.place).unwrap();
        Ok(true)
    }
}

fn frame(kind: FrameType, payload: &[u8]) -> Frame {
    Frame { kind, stream_id: 1, payload: payload.to_vec() }
}

/// The archive of a folder, for which there is always credit.
fn packed(source: &Path) -> Result<(Vec<u8>, CopyOutcome), Failure> {
    let (talk, mut archive) = (Talk::default(), Vec::new());
    let sent = send_dir(&talk, &Held::new(source.to_owned()), r"C:\from\", |kind, piece| {
        assert_eq!(kind, FrameType::Data);
        assert!((1..=MAX_PAYLOAD_LEN).contains(&piece.len()));
        archive.extend_from_slice(piece);
        talk.hear(&frame(FrameType::Credit, &CreditPayload(piece.len() as u32).encode()))
    });
    sent.map(|outcome| (archive, outcome))
}

/// Unpacks an archive that comes in pieces of `size`, each once there is credit for it.
fn unpacked_by(
    size: usize,
    limits: PaxLimits,
    archive: &[u8],
    target: Target,
) -> Result<CopyOutcome, Failure> {
    let (talk, mut pieces) = (Talk::default(), archive.chunks(size));
    let hear_next = |talk: &Talk, pieces: &mut std::slice::Chunks<'_, u8>| {
        assert!(talk.hear(&frame(FrameType::Data, pieces.next().unwrap_or_default())));
    };
    hear_next(&talk, &mut pieces);
    let mut owed = archive.len().min(size);
    let taken = take_dir_within(limits, &talk, target, |kind, credit| {
        assert_eq!(kind, FrameType::Credit);
        owed -= CreditPayload::decode(credit).unwrap().0 as usize;
        if owed == 0 {
            owed = pieces.as_slice_len().min(size);
            hear_next(&talk, &mut pieces);
        }
        true
    });
    if taken.is_ok() {
        assert_eq!(owed, 0);
    }
    taken
}

/// How many bytes are still to come.
trait Left {
    fn as_slice_len(&self) -> usize;
}

impl Left for std::slice::Chunks<'_, u8> {
    fn as_slice_len(&self) -> usize {
        self.clone().map(<[u8]>::len).sum()
    }
}

fn unpacked(archive: &[u8], target: Target) -> Result<CopyOutcome, Failure> {
    unpacked_by(MAX_PAYLOAD_LEN, limits(), archive, target)
}

fn refusal(done: Result<CopyOutcome, Failure>) -> Refusal {
    match done {
        Err(Failure::Refused(refusal)) => refusal,
        other => panic!("it should be refused: {other:?}"),
    }
}

/// An archive of files with one letter in each, and of folders, whose names end with a slash.
fn archive(names: &[&str]) -> Vec<u8> {
    let mut out = Vec::new();
    for name in names {
        if name.ends_with('/') {
            out.extend_from_slice(&encode_entry_headers(name, true, 0, 0o755, true).unwrap());
        } else {
            out.extend_from_slice(&encode_entry_headers(name, false, 1, 0o644, true).unwrap());
            out.push(b'x');
            out.resize(out.len() + TAR_BLOCK_SIZE - 1, 0);
        }
    }
    out.extend_from_slice(&[0u8; TAR_BLOCK_SIZE * 2]);
    out
}

/// The header of an empty file whose name or type no writer of ours would write.
fn hostile(name: &str, typeflag: u8) -> Vec<u8> {
    let mut block = encode_entry_headers("x", false, 0, 0o644, true).unwrap();
    assert_eq!(block.len(), TAR_BLOCK_SIZE);
    block[..100].fill(0);
    block[..name.len()].copy_from_slice(name.as_bytes());
    block[156] = typeflag;
    block[148..156].fill(b' ');
    let sum: u32 = block.iter().map(|&byte| u32::from(byte)).sum();
    block[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    block.resize(TAR_BLOCK_SIZE * 3, 0);
    block
}

fn fill(source: &Path) {
    let long = "l".repeat(120);
    let deep: PathBuf = std::iter::repeat_n("a folder of a longer name", 15).collect();
    assert!(deep.as_os_str().len() > 260);
    for folder in [Path::new("empty/in/empty"), Path::new("a"), Path::new("Übung é"), &deep, long.as_ref()]
    {
        fs::create_dir_all(source.join(folder)).unwrap();
    }
    let big: Vec<u8> = (0..700_001_u32).map(|number| (number % 251) as u8).collect();
    for (name, bytes) in [
        (Path::new("nothing"), &b""[..]),
        (Path::new("a/one"), b"1"),
        (Path::new("a/block"), &[b'b'; TAR_BLOCK_SIZE]),
        (Path::new("a.txt"), b"beside the folder"),
        (Path::new("Übung é/日本 😀.txt"), b"utf-8"),
        (Path::new("big"), &big),
        (&Path::new(&long).join(&long), b"long"),
        (&deep.join("file"), b"deep"),
    ] {
        fs::write(source.join(name), bytes).unwrap();
    }
}

#[test]
fn a_folder_comes_out_and_goes_in_as_it_was_through_every_window() {
    let scratch = Scratch::new();
    let source = scratch.path("from");
    fs::create_dir(&source).unwrap();
    fill(&source);
    let whole = tree(&source);
    let bytes = whole.values().flatten().map(|file| file.len() as u64).sum();
    for (number, window) in [LEAST_WINDOW, LEAST_WINDOW + 1, INITIAL_CREDIT].into_iter().enumerate() {
        let place = format!("to {number}");
        // Each hears what the other says, and calls a byte over the window a mistake.
        let (out, back) = (Talk::with_window(window), Talk::with_window(window));
        let target = Target::new(&scratch, &place);
        thread::scope(|scope| {
            let sending = scope.spawn(|| {
                let sent = send_dir(&out, &Held::new(source.clone()), "from", |kind, piece| {
                    back.hear(&frame(kind, piece))
                });
                assert!(back.hear(&frame(FrameType::Data, b"")));
                sent
            });
            let taken = take_dir(&back, target, |kind, credit| out.hear(&frame(kind, credit)));
            let copied = CopyOutcome { files: 8, bytes };
            assert_eq!((sending.join().unwrap(), taken), (Ok(copied), Ok(copied)));
        });
        assert!(tree(&scratch.path(&place)) == whole);
    }
    assert_eq!(scratch.names(), ["from", "to 0", "to 1", "to 2"]);
}

#[test]
fn an_empty_folder_is_no_files_and_only_an_archives_end() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path("from")).unwrap();
    let (archive, sent) = packed(&scratch.path("from")).unwrap();
    assert_eq!((archive.as_slice(), sent), (&[0; TAR_BLOCK_SIZE * 2][..], CopyOutcome::default()));
    assert_eq!(unpacked(&archive, Target::new(&scratch, "to")), Ok(CopyOutcome::default()));
    assert_eq!(tree(&scratch.0).into_keys().collect::<Vec<_>>(), ["from", "to"]);
}

#[test]
fn a_folder_always_makes_the_same_archive_and_it_is_taken_in_pieces_of_any_size() {
    let scratch = Scratch::new();
    let names = ["b/", "b/z", "b/a/", "a", "B2", "b.txt"];
    for from in ["one", "two"] {
        fs::create_dir_all(scratch.path(from).join("b/a")).unwrap();
        let mut files: Vec<_> = names.iter().filter(|name| !name.ends_with('/')).collect();
        if from == "two" {
            files.reverse();
        }
        files.iter().for_each(|name| fs::write(scratch.path(from).join(name), "x").unwrap());
    }
    let (first, _) = packed(&scratch.path("one")).unwrap();
    assert!(first == packed(&scratch.path("two")).unwrap().0);
    assert!(first == archive(&["B2", "a", "b/", "b/a/", "b/z", "b.txt"]));
    for size in [1, 511, 513] {
        let place = format!("to {size}");
        let taken = unpacked_by(size, limits(), &first, Target::new(&scratch, &place));
        assert_eq!(taken, Ok(CopyOutcome { files: 4, bytes: 4 }));
        assert!(tree(&scratch.path(&place)) == tree(&scratch.path("one")));
    }
}

#[test]
fn a_link_or_a_device_in_the_source_is_refused_and_a_link_is_named() {
    let scratch = Scratch::new();
    let source = scratch.path("from");
    fs::create_dir_all(source.join("a/b")).unwrap();
    for (name, to) in [("a/b/link", "/etc/passwd"), ("a/b/folder", "/etc"), ("a/b/gone", "nowhere")] {
        symlink(to, source.join(name)).unwrap();
        let refused = refusal(packed(&source).map(|(_, outcome)| outcome));
        assert!(refused.message.contains("not followed"), "{refused:?}");
        // The slash after the source's own path isn't there twice.
        assert_eq!(refused.skipped, [format!(r"C:\from\{}", name.replace('/', r"\"))]);
        fs::remove_file(source.join(name)).unwrap();
    }
    let _socket = UnixListener::bind(source.join("socket")).unwrap();
    assert!(fs::symlink_metadata(source.join("socket")).unwrap().file_type().is_socket());
    let refused = refusal(packed(&source).map(|(_, outcome)| outcome));
    assert!(refused.message.contains("a device") && refused.skipped.is_empty(), "{refused:?}");
}

/// A folder with one file that says it has another length, or that becomes something else once it is opened.
struct Changing {
    length: u64,
    opened: Kind,
    name: Option<String>,
}

impl Folder for Changing {
    fn list(&self, _most: usize) -> io::Result<Vec<Listed>> {
        Ok(vec![Listed { name: self.name.clone(), kind: Kind::File }])
    }

    fn open_folder(&self, _name: &str) -> io::Result<(Kind, Self)> {
        unreachable!("there is none")
    }
}

impl DirSource for Changing {
    type File = &'static [u8];

    fn open_file(&self, _name: &str) -> io::Result<(Kind, u64, &'static [u8])> {
        Ok((self.opened, self.length, b"12345"))
    }
}

#[test]
fn a_source_that_changes_while_it_is_copied_is_no_copy() {
    let send = |length, opened, name: Option<&str>| {
        let source = Changing { length, opened, name: name.map(str::to_owned) };
        send_dir(&Talk::default(), &source, "from", |_, _| true)
    };
    assert_eq!(send(5, Kind::File, Some("a")), Ok(CopyOutcome { files: 1, bytes: 5 }));
    for (length, how) in [(4, "longer"), (0, "longer"), (6, "shorter"), (1 << 30, "shorter")] {
        let broken = send(length, Kind::File, Some("a"));
        assert!(matches!(&broken, Err(Failure::Broken(why)) if why.contains(how)), "{length}: {broken:?}");
    }
    assert_eq!(refusal(send(5, Kind::Link, Some("a"))).skipped, [r"from\a"]);
    assert!(refusal(send(5, Kind::Folder, Some("a"))).message.contains("changed"));
    assert!(refusal(send(5, Kind::File, None)).message.contains("no Unicode"));
    for name in ["a:b", "NUL", "a ", "a?"] {
        let message = refusal(send(5, Kind::File, Some(name))).message;
        assert!(message.contains("can't be copied"), "{name}: {message}");
    }
}

#[test]
fn a_folder_with_too_much_in_it_is_refused_on_either_side() {
    let scratch = Scratch::new();
    let source = scratch.path("from");
    fs::create_dir_all(source.join("a")).unwrap();
    for name in ["a/1", "a/2", "b"] {
        fs::write(source.join(name), "x").unwrap();
    }
    let (archive, copied) = packed(&source).unwrap();
    for (max_entries, max_bytes, why) in
        [(4, 3, None), (3, 3, Some("3 entries")), (1, 3, Some("1 entries")), (4, 2, Some("2 bytes"))]
    {
        let limits = PaxLimits { max_entries, max_bytes, ..limits() };
        let (from, talk) = (Held::new(source.clone()), Talk::default());
        let sent = send_dir_within(limits, &talk, &from, "from", |_, _| true);
        let taken = unpacked_by(MAX_PAYLOAD_LEN, limits, &archive, Target::new(&scratch, "to"));
        for done in [sent, taken] {
            match why {
                None => assert_eq!(done, Ok(copied)),
                Some(why) => assert!(refusal(done).message.contains(why)),
            }
        }
        let _ = fs::remove_dir_all(scratch.path("to"));
        assert_eq!(scratch.names(), ["from"]);
    }
}

#[test]
fn an_archive_that_leads_elsewhere_or_is_cut_leaves_nothing() {
    let scratch = Scratch::new();
    let whole = archive(&["a/", "a/file", "b"]);
    let after = |more: Vec<u8>| [&whole[..whole.len() - TAR_BLOCK_SIZE * 2], &more].concat();
    let mut hostiles: Vec<_> = [
        ("../out", b'0', "unsafe path"),
        ("a/../../out", b'0', "unsafe path"),
        ("/out", b'0', "unsafe path"),
        (r"a\out", b'0', "unsafe path"),
        ("C:out", b'0', "unsafe path"),
        ("file:stream", b'0', "unsafe path"),
        ("a/NUL", b'0', "unsafe path"),
        ("hardlink", b'1', "unsupported archive entry"),
        ("symlink", b'2', "unsupported archive entry"),
        ("device", b'3', "unsupported archive entry"),
        ("fifo", b'6', "unsupported archive entry"),
        ("b/below a file", b'0', "conflicting"),
    ]
    .map(|(name, typeflag, why)| (after(hostile(name, typeflag)), why))
    .into();
    // Without its end, in the middle of a file, and nothing at all.
    for length in [whole.len() - TAR_BLOCK_SIZE, TAR_BLOCK_SIZE * 2, TAR_BLOCK_SIZE * 2 + 1, 0] {
        hostiles.push((whole[..length].to_vec(), "ended before"));
    }
    hostiles.push((vec![b'x'; 1000], "malformed"));
    for (archive, why) in hostiles {
        let message = refusal(unpacked(&archive, Target::new(&scratch, "to"))).message;
        assert!(message.contains(why), "{why}: {message}");
        assert!(scratch.names().is_empty(), "{why}: {:?}", scratch.names());
    }
}

#[test]
fn names_that_windows_takes_for_the_same_are_refused() {
    let scratch = Scratch::new();
    for names in [
        &["a", "a"][..],
        &["a", "A"],
        &["a/", "A/"],
        &["a", "A/"],
        &["a/", "A"],
        &["dir/a", "dir/A"],
        // What only the disk knows of.
        &["é", "É"],
        &["é/", "É/"],
        &["é/a", "É/b"],
        &["a/x", "A/y"],
    ] {
        let message = refusal(unpacked(&archive(names), Target::new(&scratch, "to"))).message;
        assert!(message.contains("duplicate or conflicting"), "{names:?}: {message}");
        assert!(scratch.names().is_empty(), "{names:?}");
    }
}

#[test]
fn folders_are_made_as_they_are_needed_in_any_order() {
    let scratch = Scratch::new();
    let names = ["a/b/1", "c", "a/b/2", "a/3", "d/", "a/", "d/e/f/", "a/b/g/4"];
    let taken = unpacked(&archive(&names), Target::new(&scratch, "to"));
    assert_eq!(taken, Ok(CopyOutcome { files: 5, bytes: 5 }));
    let made: Vec<_> = tree(&scratch.path("to")).into_keys().collect();
    let all = ["a", "a/3", "a/b", "a/b/1", "a/b/2", "a/b/g", "a/b/g/4", "c", "d", "d/e", "d/e/f"];
    assert_eq!(made, all);
}

#[test]
fn a_place_that_is_taken_stays_as_it_was() {
    let scratch = Scratch::new();
    let archive = archive(&["a/", "a/file"]);
    let takes: [fn(&Path); 3] = [
        |place| fs::create_dir(place).unwrap(),
        |place| fs::write(place, "old").unwrap(),
        |place| symlink("/etc", place).unwrap(),
    ];
    for take in takes {
        let target = Target { before: take, ..Target::new(&scratch, "to") };
        assert!(refusal(unpacked(&archive, target)).message.contains("already exists"));
        assert_eq!(tree(&scratch.0).into_keys().collect::<Vec<_>>(), ["to"]);
        let to = scratch.path("to");
        if kind_of(&to).unwrap() == Kind::Folder { fs::remove_dir(to) } else { fs::remove_file(to) }.unwrap();
    }
}

#[test]
fn a_copy_that_is_over_before_its_end_leaves_nothing() {
    let archive = archive(&["a/", "a/b/", "a/b/1", "a/2"]);
    for (end, failure) in [
        ((|talk| assert!(talk.hear(&frame(FrameType::Cancel, b"")))) as fn(&Talk), Failure::Cancelled),
        (Talk::unheard, Failure::Unheard),
    ] {
        // In the middle of a file, between two entries, and when all but the end is there.
        for length in [TAR_BLOCK_SIZE * 2 + 1, TAR_BLOCK_SIZE * 5, archive.len()] {
            let scratch = Scratch::new();
            let (talk, target) = (Talk::default(), Target::new(&scratch, "to"));
            assert!(talk.hear(&frame(FrameType::Data, &archive[..length])));
            let taken = take_dir(&talk, target, |_, _| {
                assert_eq!(scratch.names(), [TEMPORARY]);
                end(&talk);
                true
            });
            assert_eq!(taken.as_ref(), Err(&failure));
            assert!(scratch.names().is_empty());
        }
        // Or at the very last moment.
        let scratch = Scratch::new();
        let (talk, target) = (Talk::default(), Target::new(&scratch, "to"));
        let mut target = Staged::new(target);
        end(&talk);
        assert_eq!(target.finish(|| talk.goes_on().is_ok()), Ok(false));
        assert_eq!(talk.why_over(), failure);
        drop(target);
        assert!(scratch.names().is_empty());
    }
}

#[test]
fn a_folder_that_waits_for_credit_is_over_with_a_cancel() {
    let scratch = Scratch::new();
    fs::write(scratch.path("big"), vec![b'x'; 300_000]).unwrap();
    for (end, failure) in [
        ((|talk| assert!(talk.hear(&frame(FrameType::Cancel, b"")))) as fn(&Talk), Failure::Cancelled),
        (Talk::unheard, Failure::Unheard),
    ] {
        let (talk, mut sent) = (Talk::with_window(100_000), 0);
        let sending = send_dir(&talk, &Held::new(scratch.0.clone()), "from", |_, piece| {
            sent += piece.len();
            if sent == 100_000 {
                end(&talk);
            }
            true
        });
        assert_eq!((sending, sent), (Err(failure), 100_000));
    }
    let gone = send_dir(&Talk::default(), &Held::new(scratch.0.clone()), "from", |_, _| false);
    assert_eq!(gone, Err(Failure::Unheard));
}

#[test]
fn a_disk_that_is_full_is_told_and_nothing_stays() {
    let scratch = Scratch::new();
    let target = Target::on(Disk { is_full: true, ..Disk::default() }, &scratch, "to");
    let message = refusal(unpacked(&archive(&["a/", "a/file"]), target)).message;
    assert!(message.contains("can't be written") && message.contains("the disk is full"), "{message}");
    assert!(scratch.names().is_empty());
}

#[test]
fn what_somebody_has_open_for_a_moment_is_removed_all_the_same() {
    let scratch = Scratch::new();
    let target = Target::on(Disk { busy: 3.into(), ..Disk::default() }, &scratch, "to");
    let cut = archive(&["a/", "a/file", "b"]);
    refusal(unpacked(&cut[..cut.len() - TAR_BLOCK_SIZE], target));
    assert!(scratch.names().is_empty());
}

#[test]
fn a_link_in_an_unfinished_folder_is_not_followed() {
    let (scratch, elsewhere) = (Scratch::new(), Scratch::new());
    fs::write(elsewhere.path("secret"), "secret").unwrap();
    let left = Held::new(scratch.path(TEMPORARY));
    fs::create_dir_all(left.path.join("a/b")).unwrap();
    symlink(&elsewhere.0, left.path.join("a/b/link")).unwrap();
    assert!(remove_all(&left).is_err());
    assert_eq!(elsewhere.names(), ["secret"]);
    assert_eq!(kind_of(&left.path.join("a/b/link")).unwrap(), Kind::Link);
    fs::remove_file(left.path.join("a/b/link")).unwrap();
    remove_all(&left).unwrap();
    assert!(scratch.names().is_empty());
}

#[test]
fn guest_side_limits_and_policy_refusals_report_typed_failure_kinds() {
    use guesthouse_guest_exec::CpFailureKind;
    let scratch = Scratch::new();
    fs::write(scratch.path("a.txt"), "123456").unwrap();
    fs::write(scratch.path("b.txt"), "789012").unwrap();
    fs::write(scratch.path("c.txt"), "345678").unwrap();

    // Early entry-limit refusal during Packing::list preserves EntryLimit.
    let tiny_entries = PaxLimits { max_entries: 2, ..limits() };
    let got =
        send_dir_within(tiny_entries, &Talk::default(), &Held::new(scratch.0.clone()), "from", |_, _| true);
    assert_eq!(refusal(got).failure_kind, Some(CpFailureKind::EntryLimit));

    // Byte-limit refusal during packing preserves ByteLimit.
    let tiny_bytes = PaxLimits { max_bytes: 10, ..limits() };
    let got =
        send_dir_within(tiny_bytes, &Talk::default(), &Held::new(scratch.0.clone()), "from", |_, _| true);
    assert_eq!(refusal(got).failure_kind, Some(CpFailureKind::ByteLimit));

    // Nested symlink refusal preserves PolicyDenied.
    let with_link = Scratch::new();
    symlink(scratch.path("a.txt"), with_link.path("link")).unwrap();
    let got = send_dir(&Talk::default(), &Held::new(with_link.0.clone()), "C:\\from", |_, _| true);
    assert_eq!(refusal(got).failure_kind, Some(CpFailureKind::PolicyDenied));
}

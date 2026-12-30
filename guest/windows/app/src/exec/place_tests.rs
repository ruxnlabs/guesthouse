//! Real files on a real disk. Only on Windows.

use super::*;
use std::fs;
use std::io::Read;
use std::os::windows::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

const TEMPORARY: &str = ".gh-cp-0123.tmp";

pub struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().join(format!("gh-copy-{}-{number}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        // By its long name and without a link, and as a person would write it.
        let folder = folder.canonicalize().unwrap();
        Self(folder.to_str().unwrap().trim_start_matches(r"\\?\").into())
    }

    pub fn path(&self, name: &str) -> String {
        format!(r"{}\{name}", self.0.display())
    }

    pub fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        let mut names: Vec<_> =
            entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// A junction, which takes no rights to make.
    pub fn junction(&self, name: &str, to: &str) {
        let made = Command::new("cmd.exe").args(["/d", "/c", "mklink", "/J", &self.path(name), to]).output();
        assert!(made.unwrap().status.success());
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn find(path: &str) -> Result<Place<'_>, Refusal> {
    Place::find(path, Side::Destination, None)
}

fn put(path: &str, bytes: &[u8]) -> Result<Option<u64>, Refusal> {
    let place = find(path)?;
    let mut begun = place.begin(TEMPORARY)?;
    begun.write(bytes).unwrap();
    begun.finish(|| true)
}

fn read(path: &str) -> Result<Vec<u8>, Refusal> {
    let mut bytes = Vec::new();
    Place::find(path, Side::Source, None)?.open()?.read_to_end(&mut bytes).unwrap();
    Ok(bytes)
}

#[test]
fn a_file_is_put_in_its_place_and_read_from_it() {
    let scratch = Scratch::new();
    let path = scratch.path("a file é.txt");
    for bytes in [&b""[..], b"first", b"the second is longer"] {
        assert_eq!(put(&path, bytes), Ok(Some(bytes.len() as u64)));
        assert_eq!((read(&path).unwrap(), fs::read(&path).unwrap()), (bytes.to_vec(), bytes.to_vec()));
        assert_eq!(scratch.names(), ["a file é.txt"]);
    }
    // Slashes of the other kind, and letters of the other case, are the same file.
    assert_eq!(read(&path.replace('\\', "/").to_uppercase()).unwrap(), b"the second is longer");
}

#[test]
fn a_path_without_a_drive_starts_at_the_users_folder() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path("folder")).unwrap();
    let home = format!(r"{}\", scratch.0.display());
    let place = Place::find(r"folder\file", Side::Destination, Some(&home)).unwrap();
    assert_eq!(place.begin(TEMPORARY).unwrap().finish(|| true), Ok(Some(0)));
    assert!(fs::exists(scratch.path(r"folder\file")).unwrap());
    for home in [None, Some(""), Some("folder")] {
        assert!(Place::find("file", Side::Source, home).is_err());
    }
}

#[test]
fn a_file_that_isnt_whole_leaves_nothing_and_changes_nothing() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    fs::write(&path, "old").unwrap();
    let place = find(&path).unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"some of it").unwrap();
    assert!(place.begin(TEMPORARY).is_err(), "it takes no name that is in use");
    drop(begun);
    assert_eq!(scratch.names(), ["file"]);
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"all of it").unwrap();
    assert_eq!(begun.finish(|| false), Ok(None));
    assert_eq!((scratch.names(), fs::read(&path).unwrap()), (vec!["file".to_owned()], b"old".to_vec()));
}

/// Names the folder in which the process below holds an unfinished file.
const HOLDS: &str = "GUESTHOUSE_COPY_TEST";

/// Not a test: a worker that is about to be ended.
#[test]
fn plays_a_worker_that_is_ended() {
    let Ok(folder) = std::env::var(HOLDS) else { return };
    let path = format!(r"{folder}\file");
    let place = find(&path).unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"some of it").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}

#[test]
fn a_process_that_is_ended_leaves_no_unfinished_file() {
    let scratch = Scratch::new();
    fs::write(scratch.path("file"), "old").unwrap();
    let mut worker = Command::new(std::env::current_exe().unwrap());
    worker.args(["--exact", "exec::place::tests::plays_a_worker_that_is_ended"]);
    let mut worker = worker.env(HOLDS, &scratch.0).spawn().unwrap();
    let wait_for = |count| {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while scratch.names().len() != count {
            assert!(std::time::Instant::now() < until, "{:?}", scratch.names());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };
    wait_for(2);
    // As the agent does it with the whole job: not one instruction of the process runs any more.
    worker.kill().unwrap();
    worker.wait().unwrap();
    wait_for(1);
    assert_eq!(fs::read(scratch.path("file")).unwrap(), b"old");
}

#[test]
fn a_file_that_cant_get_its_place_is_gone() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    let place = find(&path).unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"all of it").unwrap();
    // A folder that comes after the last look can't be replaced by a file.
    let refused = begun.finish(|| fs::create_dir(&path).is_ok()).unwrap_err();
    assert!(refused.message.contains("can't be written"), "{refused:?}");
    assert_eq!(scratch.names(), ["file"]);
    assert!(fs::metadata(&path).unwrap().is_dir());
}

#[test]
fn what_a_worker_left_is_removed_by_its_name_and_nothing_else_is() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    fs::write(&path, "old").unwrap();
    fs::write(scratch.path(TEMPORARY), "some of it").unwrap();
    let place = find(&path).unwrap();
    for name in ["file", "", r".gh-cp-01\..\file.tmp", ".gh-cp-01.tmp:x"] {
        assert!(remove_temporary_in_folder(place.folder(), name).is_err(), "{name}");
        assert!(place.begin(name).is_err(), "{name}");
    }
    assert_eq!(scratch.names(), [TEMPORARY, "file"]);
    // The second time there is none, which is as good.
    for _ in 0..2 {
        assert_eq!(remove_temporary_in_folder(place.folder(), TEMPORARY), Ok(()));
        assert_eq!(scratch.names(), ["file"]);
    }
    assert_eq!(fs::read(&path).unwrap(), b"old");
}

#[test]
fn a_junction_with_an_unfinished_files_name_stays_and_a_folder_goes() {
    let (scratch, elsewhere) = (Scratch::new(), Scratch::new());
    fs::write(elsewhere.path("secret"), "secret").unwrap();
    fs::create_dir_all(scratch.path(&format!(r"{TEMPORARY}\a\b"))).unwrap();
    fs::write(scratch.path(&format!(r"{TEMPORARY}\a\file")), "some of it").unwrap();
    scratch.junction(".gh-cp-02.tmp", &elsewhere.path(""));
    let path = scratch.path("file");
    let place = find(&path).unwrap();
    let refused = remove_temporary_in_folder(place.folder(), ".gh-cp-02.tmp").unwrap_err();
    assert!(refused.message.contains("no file"), "{refused:?}");
    assert_eq!(remove_temporary_in_folder(place.folder(), TEMPORARY), Ok(()));
    assert_eq!(scratch.names(), [".gh-cp-02.tmp"]);
    assert_eq!(elsewhere.names(), ["secret"]);
}

#[test]
fn a_file_that_somebody_holds_open_is_told_to_be_left() {
    let scratch = Scratch::new();
    let (path, left) = (scratch.path("file"), scratch.path(TEMPORARY));
    fs::write(&left, "some of it").unwrap();
    let place = find(&path).unwrap();
    // So that nobody may delete it meanwhile.
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(&left).unwrap();
    assert!(
        remove_temporary_in_folder(place.folder(), TEMPORARY)
            .unwrap_err()
            .message
            .contains("can't be removed")
    );
    drop(held);
    assert_eq!(remove_temporary_in_folder(place.folder(), TEMPORARY), Ok(()));
    assert!(scratch.names().is_empty());
}

#[test]
fn a_file_that_somebody_reads_is_replaced_for_the_next_one() {
    let scratch = Scratch::new();
    let path = scratch.path("file");
    fs::write(&path, "old").unwrap();
    // As std opens it, which lets it be deleted meanwhile.
    let (mut old, mut was) = (File::open(&path).unwrap(), String::new());
    assert_eq!(put(&path, b"new"), Ok(Some(3)));
    old.read_to_string(&mut was).unwrap();
    assert_eq!((was.as_str(), fs::read(&path).unwrap()), ("old", b"new".to_vec()));
}

#[test]
fn no_junction_is_followed() {
    let (scratch, elsewhere) = (Scratch::new(), Scratch::new());
    fs::write(elsewhere.path("secret"), "secret").unwrap();
    scratch.junction("link", &elsewhere.path(""));
    let link = scratch.path("link");
    let inside = scratch.path(r"link\secret");
    assert_eq!(read(&inside).unwrap_err().skipped, [link.as_str()]);
    assert_eq!(put(&inside, b"x").unwrap_err().skipped, [link.as_str()]);
    assert_eq!(put(&scratch.path(r"link\new"), b"x").unwrap_err().skipped, [link.as_str()]);
    assert_eq!(read(&link).unwrap_err().skipped, [link.as_str()]);
    assert_eq!(put(&link, b"x").unwrap_err().skipped, [link.as_str()]);
    assert_eq!(elsewhere.names(), ["secret"]);
    assert_eq!(fs::read(elsewhere.path("secret")).unwrap(), b"secret");
}

#[test]
fn no_symbolic_link_to_a_file_is_followed() {
    let scratch = Scratch::new();
    fs::write(scratch.path("secret"), "secret").unwrap();
    let link = scratch.path("link");
    // Only an administrator or a developer's Windows may make one.
    if std::os::windows::fs::symlink_file(scratch.path("secret"), &link).is_err() {
        return;
    }
    assert_eq!(read(&link).unwrap_err().skipped, [link.as_str()]);
    assert_eq!(put(&link, b"x").unwrap_err().skipped, [link.as_str()]);
    assert_eq!(read(&format!(r"{link}\below")).unwrap_err().skipped, [link.as_str()]);
    assert_eq!(fs::read(scratch.path("secret")).unwrap(), b"secret");
}

#[test]
fn what_is_no_file_is_refused() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path("folder")).unwrap();
    fs::write(scratch.path("file"), "").unwrap();
    let why = |refused: Result<Vec<u8>, Refusal>| refused.unwrap_err().message;
    assert_eq!(why(read(&scratch.path("folder"))), "source is a directory; folder copy is not supported yet");
    let refused = put(&scratch.path("folder"), b"x").unwrap_err().message;
    assert_eq!(refused, "destination is a directory; folder copy is not supported yet");
    assert_eq!(why(read(&scratch.path("missing"))), "source is not there");
    assert_eq!(why(read(&scratch.path(r"file\below"))), "a folder of the path is not a folder");
    assert!(why(read(&scratch.path(r"missing\below"))).contains("can't be opened"));
    assert!(put(&scratch.path(r"missing\below"), b"x").is_err());
    assert_eq!(scratch.names(), ["file", "folder"]);
}

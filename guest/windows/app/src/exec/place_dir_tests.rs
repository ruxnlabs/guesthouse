//! Real folders on a real disk. Only on Windows.

use super::*;
use crate::exec::copy::{CopyOutcome, Failure, Talk};
use crate::exec::dir_copy::{send_dir, take_dir};
use crate::exec::place::remove_temporary_in_folder;
use crate::exec::place::tests::Scratch;
use guesthouse_guest_exec::{Frame, FrameType};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const TEMPORARY: &str = ".gh-cp-0123.tmp";

/// By a path that may be longer than Windows takes otherwise.
fn long(path: &str) -> PathBuf {
    format!(r"\\?\{path}").into()
}

/// All that is below, with what the files hold.
fn tree(folder: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let (mut found, mut left) = (BTreeMap::new(), vec![folder.to_owned()]);
    while let Some(next) = left.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            let is_folder = path.is_dir();
            let name = path.strip_prefix(folder).unwrap().to_owned();
            found.insert(name, (!is_folder).then(|| fs::read(&path).unwrap()));
            if is_folder {
                left.push(path);
            }
        }
    }
    found
}

fn data(payload: &[u8]) -> Frame {
    Frame { kind: FrameType::Data, stream_id: 1, payload: payload.to_vec() }
}

fn packed(path: &str) -> Result<(Vec<u8>, CopyOutcome), Failure> {
    let mut archive = Vec::new();
    let sent = send_dir(&Talk::default(), &open_source(path, None)?, path, |_, piece| {
        archive.extend_from_slice(piece);
        true
    });
    sent.map(|outcome| (archive, outcome))
}

/// For an archive that the first window has room for.
fn unpacked(path: &str, archive: &[u8]) -> Result<CopyOutcome, Failure> {
    let place = DirPlace::find(path, None)?;
    let talk = Talk::default();
    for piece in archive.chunks(60_000).chain([&[][..]]) {
        assert!(talk.hear(&data(piece)));
    }
    take_dir(&talk, place.begin(TEMPORARY)?, |_, _| true)
}

fn refusal<T: std::fmt::Debug>(done: Result<T, Failure>) -> Refusal {
    match done {
        Err(Failure::Refused(refusal)) => refusal,
        other => panic!("it should be refused: {other:?}"),
    }
}

#[test]
fn a_folder_is_read_and_made_again_as_it_was() {
    let scratch = Scratch::new();
    let from = scratch.path("from");
    let deep = [r"\a folder of a longer name"; 15].concat();
    assert!(deep.len() > 260);
    fs::create_dir_all(long(&format!("{from}{deep}"))).unwrap();
    fs::create_dir_all(format!(r"{from}\empty\in")).unwrap();
    fs::write(long(&format!(r"{from}{deep}\file")), "deep").unwrap();
    fs::write(format!(r"{from}\é 日本.txt"), "utf-8").unwrap();
    fs::write(format!(r"{from}\nothing"), "").unwrap();
    // More than one piece of a listing has room for.
    fs::create_dir(format!(r"{from}\many")).unwrap();
    for number in 0..300 {
        fs::write(format!(r"{from}\many\{}{number}", "n".repeat(90)), "").unwrap();
    }
    let (archive, sent) = packed(&format!(r"{from}\")).unwrap();
    assert_eq!(sent, CopyOutcome { files: 303, bytes: 9 });
    // Slashes of both kinds, and one at the end.
    let to = scratch.path("to");
    assert_eq!(unpacked(&format!("{}/", to.replace('\\', "/")), &archive), Ok(sent));
    assert!(tree(&long(&from)) == tree(&long(&to)));
    assert_eq!(scratch.names(), ["from", "to"]);
}

#[test]
fn an_empty_folder_and_one_without_a_drive_are_copied() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path("from")).unwrap();
    let home = scratch.0.to_str().unwrap();
    let source = open_source("from", Some(home)).unwrap();
    assert_eq!(send_dir(&Talk::default(), &source, "from", |_, _| true), Ok(CopyOutcome::default()));
    let names = |folder: Open| {
        let listed = folder.list(9).unwrap().into_iter();
        listed.map(|entry| (entry.name.unwrap(), entry.kind)).collect::<Vec<_>>()
    };
    assert_eq!(names(source), []);
    // The user's folder itself, which has no name in the path.
    assert_eq!(names(open_source(".", Some(home)).unwrap()), [("from".to_owned(), Kind::Folder)]);
    assert!(DirPlace::find(".", Some(home)).is_err());
    let place = DirPlace::find("to", Some(home)).unwrap();
    assert_eq!(place.begin(TEMPORARY).unwrap().finish(|| true), Ok(true));
    assert_eq!(scratch.names(), ["from", "to"]);
}

#[test]
fn a_source_that_is_no_folder_is_refused() {
    let scratch = Scratch::new();
    fs::write(scratch.path("file"), "").unwrap();
    for (name, why) in [("file", "source is not a directory"), ("missing", "source is not there")] {
        assert_eq!(refusal(packed(&scratch.path(name))).message, why);
    }
}

#[test]
fn a_place_that_is_taken_is_refused_early_and_late() {
    let scratch = Scratch::new();
    fs::write(scratch.path("file"), "old").unwrap();
    fs::create_dir(scratch.path("folder")).unwrap();
    for name in ["file", "folder", "FOLDER"] {
        let path = scratch.path(name);
        let refused = DirPlace::find(&path, None).unwrap().check().unwrap_err();
        assert_eq!(refused, is_taken());
    }
    let path = scratch.path("new");
    let place = DirPlace::find(&path, None).unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    // After the last look, so Windows itself has to refuse it.
    assert_eq!(begun.finish(|| fs::create_dir(&path).is_ok()), Err(is_taken()));
    drop(begun);
    remove_temporary_in_folder(place.folder(), TEMPORARY).unwrap();
    assert_eq!(scratch.names(), ["file", "folder", "new"]);
    assert_eq!(fs::read(scratch.path("file")).unwrap(), b"old");
}

#[test]
fn no_junction_is_followed_on_the_way_or_in_a_folder() {
    let (scratch, elsewhere) = (Scratch::new(), Scratch::new());
    fs::create_dir(elsewhere.path("folder")).unwrap();
    fs::create_dir(scratch.path("from")).unwrap();
    scratch.junction("link", &elsewhere.path(""));
    scratch.junction(r"from\inside", &elsewhere.path(""));
    let link = scratch.path("link");
    assert_eq!(refusal(packed(&link)).skipped, [link.as_str()]);
    assert_eq!(refusal(packed(&scratch.path(r"link\folder"))).skipped, [link.as_str()]);
    assert_eq!(refusal(packed(&scratch.path("from"))).skipped, [scratch.path(r"from\inside")]);
    assert_eq!(refusal(unpacked(&link, &[0; 1024])).skipped, [link.as_str()]);
    assert_eq!(refusal(unpacked(&scratch.path(r"link\new"), &[0; 1024])).skipped, [link.as_str()]);
    assert_eq!(elsewhere.names(), ["folder"]);
}

#[test]
fn a_folder_that_isnt_whole_is_gone_with_what_is_read_only_in_it() {
    let scratch = Scratch::new();
    let path = scratch.path("to");
    let place = DirPlace::find(&path, None).unwrap();
    // As one whose worker was ended leaves it.
    let begun = place.begin(TEMPORARY).unwrap();
    let folder = begun.folder().make_folder("a").unwrap();
    let mut file = folder.make_file("file").unwrap();
    file.write_all(b"some of it").unwrap();
    Open::keep(file).unwrap();
    assert_eq!(folder.make_file("FILE").err().map(|error| error.kind()), Some(ErrorKind::AlreadyExists));
    drop((folder, begun));
    let left = scratch.path(&format!(r"{TEMPORARY}\a\file"));
    let mut permissions = fs::metadata(&left).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&left, permissions).unwrap();
    // The second time there is none, which is as good.
    for _ in 0..2 {
        assert_eq!(remove_temporary_in_folder(place.folder(), TEMPORARY), Ok(()));
        assert!(scratch.names().is_empty());
    }
    // An archive that is cut is noticed at its end.
    assert!(refusal(unpacked(&path, &[0; 512])).message.contains("ended before"));
    assert!(scratch.names().is_empty());
}

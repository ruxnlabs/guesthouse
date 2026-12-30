use super::*;
use crate::sys::tests::never_to_be_run;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

const TEMPORARY: &str = ".gh-cp-0123.tmp";

/// A folder that is the user's home in a test.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let folder = std::env::temp_dir().canonicalize().unwrap();
        let folder = folder.join(format!("exec-agent-{}-place-{name}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        Self(folder)
    }

    fn find<'a>(&self, path: &'a str) -> Result<Place<'a>, Refusal> {
        Place::find(path, Side::Destination, Some(&self.0))
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn a_path_is_taken_apart_without_what_means_nothing() {
    let found = |path| {
        let Names { from_root, names } = names(path, Side::Source).unwrap();
        (from_root, names.into_iter().map(|(name, end)| (name, &path[..end])).collect::<Vec<_>>())
    };
    assert_eq!(found("/a/é b/c"), (true, vec![("a", "/a"), ("é b", "/a/é b"), ("c", "/a/é b/c")]));
    assert_eq!(found(".//a/./b"), (false, vec![("a", ".//a"), ("b", ".//a/./b")]));
    assert_eq!(found("..."), (false, vec![("...", "...")]));
    for path in ["", "/", ".", "..", "a/", "a/.", "a/..", "a/../b", "../a", "a\0b"] {
        assert!(names(path, Side::Source).is_err(), "{path:?}");
    }
}

#[test]
fn a_relative_path_starts_at_home() {
    let home = Home::new("relative");
    fs::create_dir(home.0.join("folder")).unwrap();
    let place = home.find("folder/file").unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"12345").unwrap();
    assert_eq!(begun.finish(|| true), Ok(Some(5)));
    assert_eq!(fs::read(home.0.join("folder/file")).unwrap(), b"12345");
    for home in [None, Some(Path::new("")), Some(Path::new("relative"))] {
        assert!(Place::find("file", Side::Source, home).is_err());
    }
}

#[test]
fn a_place_stays_in_the_folder_it_was_found_in() {
    let home = Home::new("moved");
    fs::create_dir(home.0.join("folder")).unwrap();
    fs::create_dir(home.0.join("elsewhere")).unwrap();
    let place = home.find("folder/file").unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.write(b"x").unwrap();
    // The folder makes way for a link while the copy is under way.
    fs::rename(home.0.join("folder"), home.0.join("moved")).unwrap();
    symlink(home.0.join("elsewhere"), home.0.join("folder")).unwrap();
    assert_eq!(begun.finish(|| true), Ok(Some(1)));
    assert_eq!(fs::read(home.0.join("moved/file")).unwrap(), b"x");
    assert_eq!(fs::read_dir(home.0.join("elsewhere")).unwrap().count(), 0);
}

#[test]
fn an_unfinished_file_is_cleared_from_its_own_folder_and_not_from_the_paths() {
    let home = Home::new("cleared");
    fs::create_dir(home.0.join("folder")).unwrap();
    let place = home.find("folder/file").unwrap();
    std::mem::forget(place.begin(TEMPORARY).unwrap());
    fs::rename(home.0.join("folder"), home.0.join("moved")).unwrap();
    fs::create_dir(home.0.join("folder")).unwrap();
    fs::write(home.0.join("folder").join(TEMPORARY), "of somebody else").unwrap();
    assert_eq!(Place::clear_in_folder(place.folder(), TEMPORARY), Ok(()));
    assert_eq!(fs::read_dir(home.0.join("moved")).unwrap().count(), 0);
    assert_eq!(fs::read_dir(home.0.join("folder")).unwrap().count(), 1);
    // Something that is no folder has nothing in it, but that isn't what was asked.
    let file = File::open(home.0.join("folder").join(TEMPORARY)).unwrap();
    assert!(Place::clear_in_folder(file.as_fd(), TEMPORARY).is_err());
}

#[test]
fn what_came_to_the_place_meanwhile_is_looked_at_again() {
    let home = Home::new("meanwhile");
    let place = home.find("file").unwrap();
    let begun = place.begin(TEMPORARY).unwrap();
    symlink("/etc/passwd", home.0.join("file")).unwrap();
    assert_eq!(begun.finish(|| true).unwrap_err().skipped, ["file"]);
    fs::remove_file(home.0.join("file")).unwrap();
    // Nor is it put there if nobody waits for it any more.
    assert_eq!(place.begin(TEMPORARY).unwrap().finish(|| false), Ok(None));
    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
}

#[test]
fn an_unfinished_file_replaces_nothing_and_is_cleared_away() {
    let home = Home::new("unfinished");
    let place = home.find("file").unwrap();
    let elsewhere = home.0.join("elsewhere");
    symlink(&elsewhere, home.0.join(TEMPORARY)).unwrap();
    assert!(place.begin(TEMPORARY).is_err());
    assert!(!elsewhere.exists());
    let clear = |name| Place::clear_in_folder(place.folder(), name);
    assert_eq!(clear(TEMPORARY), Ok(()));
    assert_eq!(clear(TEMPORARY), Ok(()), "it is gone already, which is as good");
    fs::write(home.0.join("other"), "").unwrap();
    for name in ["", "other", ".gh-cp-/../other"] {
        assert!(clear(name).is_err() && place.begin(name).is_err(), "{name}");
    }
    assert!(home.0.join("other").exists());
}

#[test]
fn a_file_that_cant_have_the_permissions_asked_for_is_not_put_in_its_place() {
    let home = Home::new("permissions");
    let there = home.0.join("file");
    fs::write(&there, "before").unwrap();
    fs::set_permissions(&there, Permissions::from_mode(0o755)).unwrap();
    let place = home.find("file").unwrap();
    let finish = |mode: Option<u32>| {
        let mut begun = place.begin(TEMPORARY).unwrap();
        begun.file = never_to_be_run();
        mode.into_iter().for_each(|mode| begun.ask_for_mode(mode));
        begun.finish(|| true)
    };
    let refused = finish(Some(0o755)).unwrap_err();
    assert!(refused.message.contains("the permissions asked for"), "{}", refused.message);
    // What was there still is, and nothing else.
    assert_eq!(fs::read(&there).unwrap(), b"before");
    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 1);
    // Those it can have are fine, and so are any others if nobody asked.
    assert_eq!(finish(Some(0o600)), Ok(Some(0)));
    fs::set_permissions(&there, Permissions::from_mode(0o755)).unwrap();
    assert_eq!(finish(None), Ok(Some(0)));
}

#[test]
fn a_mode_that_is_asked_for_never_has_a_file_run_as_its_owner() {
    let home = Home::new("mode");
    let place = home.find("file").unwrap();
    let mut begun = place.begin(TEMPORARY).unwrap();
    begun.ask_for_mode(0o7751);
    assert_eq!(begun.finish(|| true), Ok(Some(0)));
    assert_eq!(fs::metadata(home.0.join("file")).unwrap().permissions().mode() & 0o7777, 0o751);
}

#[test]
fn clear_in_folder_removes_staged_directory_tree_with_readonly_and_inaccessible_subdirs() {
    let home = Home::new("clear-dir-tree");
    let stage = home.0.join(TEMPORARY);
    let ro_sub = stage.join("ro_sub");
    let locked_sub = stage.join("locked_sub");
    fs::create_dir_all(&ro_sub).unwrap();
    fs::create_dir_all(&locked_sub).unwrap();
    fs::write(ro_sub.join("file.txt"), b"data").unwrap();
    fs::set_permissions(ro_sub.join("file.txt"), Permissions::from_mode(0o444)).unwrap();
    fs::write(locked_sub.join("inner.txt"), b"secret").unwrap();
    fs::set_permissions(&ro_sub, Permissions::from_mode(0o555)).unwrap();
    fs::set_permissions(&locked_sub, Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&stage, Permissions::from_mode(0o555)).unwrap();

    let parent = sys::open_start(&home.0).unwrap();
    assert_eq!(Place::clear_in_folder(parent.as_fd(), TEMPORARY), Ok(()));
    assert!(!stage.exists());
    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
}

#[test]
fn clear_in_folder_refuses_symlinks_inside_staged_directory_without_following_them() {
    let home = Home::new("clear-dir-link");
    let outside = Home::new("clear-dir-outside");
    let keep = outside.0.join("keep.txt");
    fs::write(&keep, b"untouched").unwrap();

    let stage = home.0.join(TEMPORARY);
    fs::create_dir(&stage).unwrap();
    symlink(&outside.0, stage.join("escape")).unwrap();

    let parent = sys::open_start(&home.0).unwrap();
    let refused = Place::clear_in_folder(parent.as_fd(), TEMPORARY).unwrap_err();
    assert!(refused.message.contains("symbolic link"), "{refused:?}");
    assert_eq!(fs::read(&keep).unwrap(), b"untouched");
}

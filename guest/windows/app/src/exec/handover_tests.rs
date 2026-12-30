//! Real handles of real folders, with this process at both ends. Only on Windows.

use super::*;
use crate::exec::copy::Side;
use crate::exec::place::tests::Scratch;
use crate::exec::place::{Place, remove_temporary_in_folder};
use std::fs;

const TEMPORARY: &str = ".gh-cp-0123.tmp";

fn take(number: u64) -> Result<OwnedHandle> {
    // SAFETY: it is this process's stand-in for itself.
    unsafe { take_folder(GetCurrentProcess(), number) }
}

/// Over to a process and taken there, both of which are this one.
fn give(folder: &OwnedHandle) -> OwnedHandle {
    // SAFETY: as above, and the number is of a handle that was just made for this.
    unsafe { given_folder(give_folder(folder, GetCurrentProcess()).unwrap()) }.unwrap()
}

#[test]
fn a_folder_that_is_moved_after_it_was_handed_over_is_still_the_one_that_is_cleared() {
    let scratch = Scratch::new();
    fs::create_dir(scratch.path("dir")).unwrap();
    let path = scratch.path(r"dir\file");
    let place = Place::find(&path, Side::Destination, None).unwrap();
    let folder = take(number_of(place.folder())).unwrap();
    assert_ne!(number_of(&folder), number_of(place.folder()));
    // The worker is ended, and it is in the one moment in which its file stays.
    drop(place);
    fs::write(scratch.path(&format!(r"dir\{TEMPORARY}")), "some of it").unwrap();
    fs::rename(scratch.path("dir"), scratch.path("dir_moved")).unwrap();
    fs::create_dir(scratch.path("dir")).unwrap();
    // The path leads to a folder without such a file by now.
    let other = Place::find(&path, Side::Destination, None).unwrap();
    assert_eq!(remove_temporary_in_folder(other.folder(), TEMPORARY), Ok(()));
    assert_eq!(fs::read_dir(scratch.path("dir_moved")).unwrap().count(), 1);
    assert_eq!(remove_temporary_in_folder(&give(&folder), TEMPORARY), Ok(()));
    assert_eq!(fs::read_dir(scratch.path("dir_moved")).unwrap().count(), 0);
}

#[test]
fn only_a_folder_is_taken_over() {
    let scratch = Scratch::new();
    fs::write(scratch.path("file"), "x").unwrap();
    let file = OwnedHandle::from(fs::File::open(scratch.path("file")).unwrap());
    let device = OwnedHandle::from(fs::File::open("NUL").unwrap());
    for handle in [&file, &device] {
        assert!(take(number_of(handle)).is_err());
        // SAFETY: it is this process's stand-in for itself.
        let given = unsafe { give_folder(handle, GetCurrentProcess()) }.unwrap();
        // SAFETY: the number is of a handle that was just made for this.
        assert!(unsafe { given_folder(given) }.is_err());
    }
    // A number that no handle has.
    assert!(take(0x7FFF_FFF0).is_err());
    // SAFETY: there is nothing by this number, so nothing is taken over.
    assert!(unsafe { given_folder(0x7FFF_FFF0) }.is_err());
}

#[test]
fn a_handle_that_never_answers_times_out_instead_of_blocking() {
    use std::sync::mpsc;
    use std::time::Instant;
    use windows_sys::Win32::Storage::FileSystem::ReadFile;
    use windows_sys::Win32::System::Pipes::CreatePipe;

    let (mut read_raw, mut write_raw): (HANDLE, HANDLE) = (null_mut(), null_mut());
    // SAFETY: both pointers are valid for the call and no child inherits the pipe handles.
    done(unsafe { CreatePipe(&mut read_raw, &mut write_raw, std::ptr::null(), 0) }).unwrap();
    // SAFETY: `CreatePipe` succeeded, so both handles are open and owned here.
    let (read_end, write_end) =
        unsafe { (OwnedHandle::from_raw_handle(read_raw), OwnedHandle::from_raw_handle(write_raw)) };
    let number = number_of(&read_end);
    let (started_tx, started_rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        let _ = started_tx.send(());
        let mut buf = [0u8; 1];
        let mut count = 0u32;
        // SAFETY: `read_end` stays open for the call, and `buf` and `count` outlive it.
        unsafe { ReadFile(read_end.as_raw_handle(), buf.as_mut_ptr(), 1, &mut count, null_mut()) };
    });
    started_rx.recv().unwrap();
    thread::sleep(Duration::from_millis(50));

    let begun = Instant::now();
    // SAFETY: it is this process's stand-in for itself.
    let result = unsafe { take_folder_within(GetCurrentProcess(), number, Duration::from_millis(200)) };
    let elapsed = begun.elapsed();
    // Closing the write end ends `ReadFile`, releasing the synchronous pipe lock so the check thread exits.
    drop(write_end);
    reader.join().unwrap();

    assert!(elapsed < Duration::from_secs(2), "take_folder took {elapsed:?}");
    let error = result.unwrap_err();
    assert!(
        error.kind() == ErrorKind::TimedOut || error.to_string().contains("no folder"),
        "unexpected error: {error}"
    );
    let until = Instant::now() + Duration::from_secs(5);
    while checks().stuck() != 0 {
        assert!(Instant::now() < until, "stuck check count did not recover");
        thread::sleep(Duration::from_millis(10));
    }
}

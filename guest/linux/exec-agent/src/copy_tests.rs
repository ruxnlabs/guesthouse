//! Real copies, each by a process of its own. This test's file plays that process if its words say so.
//!
//! Where no cgroups can be made, the processes are in a pretend one, which can't kill them.

use super::*;
use crate::cgroup::KILL_FOR;
use crate::cgroup::tests::{Pretend, can_make_groups};
use crate::test_host::{Host, PATIENCE, exec_open};
use guesthouse_guest_exec::{ClientEvent, CpOpen, CpPutOpen, INITIAL_CREDIT};
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;

const MIB: usize = 1024 * 1024;

/// Not a test: the copy's process of the tests below.
#[test]
fn plays_a_worker() {
    let words = std::env::args_os().skip_while(|word| word != copy_worker::WORD);
    if copy_worker::run(words).is_some() {
        std::process::exit(0);
    }
}

/// A folder of the test's own, that the copies' user may write in.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let folder = std::env::temp_dir().canonicalize().unwrap();
        let folder = folder.join(format!("exec-agent-{}-copy-{number}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o777)).unwrap();
        Self(folder)
    }

    fn path(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_owned()
    }

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        fs::write(self.0.join(name), bytes).unwrap();
        self.path(name)
    }

    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.0).unwrap();
        let mut names: Vec<_> =
            entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        names
    }

    /// Waits until the unfinished file of a copy that nobody hears of any more is gone.
    fn wait_until_clean(&self) {
        let until = Instant::now() + PATIENCE;
        while self.names().iter().any(|name| name.starts_with(".gh-cp-")) {
            assert!(Instant::now() < until, "{:?}", self.names());
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Copies run as the tests' own user, or as one that every system has if that is root.
fn runner() -> Runner {
    Runner::new(None, (sys::effective_uid() == 0).then(|| "daemon".to_owned()))
}

/// The host, and the pretend cgroup if there is no real one.
fn host() -> (Host, Option<Pretend>) {
    if can_make_groups() {
        let runner = runner();
        return (Host::for_all(4, move |ticket, open| runner.serve_any(ticket, &open)), None);
    }
    let pretend = Pretend::new(false);
    (host_in(&pretend), Some(pretend))
}

/// Real copies in a pretend cgroup, which can say of itself that something is still in it.
fn host_in(pretend: &Pretend) -> Host {
    let (runner, group) = (runner(), pretend.opener());
    Host::for_all(4, move |ticket, open| serve(&runner, Ok(group()), ticket, &open))
}

fn get(host: &mut Host, path: &str) -> u32 {
    host.open(&OpenKind::CpGet(CpOpen { path: path.to_owned(), recursive: false }))
}

fn put(host: &mut Host, path: &str) -> u32 {
    host.open(&OpenKind::CpPut(CpPutOpen {
        path: path.to_owned(),
        size_hint: None,
        mode: None,
        recursive: false,
    }))
}

/// The file, if its end was said, and the RESULT, which has to come right after that.
fn receive(host: &mut Host, stream_id: u32) -> (Option<Vec<u8>>, CpResultPayload) {
    let (mut file, mut is_whole) = (Vec::new(), false);
    loop {
        match host.next_event() {
            ClientEvent::Data { stream_id: from, bytes } if from == stream_id && !is_whole => {
                is_whole = bytes.is_empty();
                file.extend_from_slice(&bytes);
                host.grant(stream_id, bytes.len());
            }
            ClientEvent::Result { stream_id: from, result } if from == stream_id => {
                let ResultPayload::Cp(result) = result else { panic!("this is no copy's: {result:?}") };
                assert_eq!(is_whole, result.error.is_none());
                return (is_whole.then_some(file), result);
            }
            event => panic!("this is not of stream {stream_id}: {event:?}"),
        }
    }
}

/// The RESULT of a copy into the guest.
fn put_result(host: &mut Host, stream_id: u32) -> CpResultPayload {
    loop {
        match host.next_event() {
            ClientEvent::Credit { stream_id: from, .. } if from == stream_id => {}
            ClientEvent::Result { stream_id: from, result: ResultPayload::Cp(result) }
                if from == stream_id =>
            {
                return result;
            }
            event => panic!("this is not of stream {stream_id}: {event:?}"),
        }
    }
}

fn put_whole(host: &mut Host, path: &str, bytes: &[u8]) -> CpResultPayload {
    let stream_id = put(host, path);
    host.send_data(stream_id, bytes);
    host.send(FrameType::Data, stream_id, &[]);
    put_result(host, stream_id)
}

fn copied(bytes: usize) -> CpResultPayload {
    CpResultPayload { files: 1, bytes: bytes as u64, ..Default::default() }
}

fn assert_refused(result: &CpResultPayload, why: &str) {
    assert_eq!(result.error, Some(ExecError::StartFailed), "{result:?}");
    assert_eq!((result.files, result.bytes), (0, 0));
    assert!(result.message.as_ref().unwrap().contains(why), "{result:?}");
}

/// Bytes that don't repeat with any frame's length.
fn some_bytes(length: usize) -> Vec<u8> {
    let mut number = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = || {
        number ^= number << 13;
        number ^= number >> 7;
        number ^= number << 17;
        number as u8
    };
    (0..length).map(|_| next()).collect()
}

#[test]
fn files_of_any_length_go_in_and_come_out_as_they_were() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    for length in [0, 1, MAX_PAYLOAD_LEN, MAX_PAYLOAD_LEN + 1, INITIAL_CREDIT as usize, 10 * MIB] {
        let (bytes, path) = (some_bytes(length), scratch.path("a file"));
        assert_eq!(put_whole(&mut host, &path, &bytes), copied(length));
        assert!(fs::read(&path).unwrap() == bytes, "{length} bytes went in as others");
        let stream_id = get(&mut host, &path);
        let (file, result) = receive(&mut host, stream_id);
        assert_eq!(result, copied(length));
        assert!(file.unwrap() == bytes, "{length} bytes came out as others");
        assert_eq!(scratch.names(), ["a file"]);
    }
}

#[test]
fn a_backslash_is_a_letter_of_a_name_and_parts_nothing() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    scratch.file("final.txt", b"another");
    let path = scratch.path(r"records\final.txt");
    assert_eq!(put_whole(&mut host, &path, b"this one"), copied(8));
    let stream_id = get(&mut host, &path);
    assert_eq!(receive(&mut host, stream_id), (Some(b"this one".to_vec()), copied(8)));
    assert_eq!(scratch.names(), ["final.txt", r"records\final.txt"]);
    assert_eq!(fs::read(scratch.path("final.txt")).unwrap(), b"another");
}

#[test]
fn a_new_file_is_the_users_and_a_replaced_one_keeps_its_permissions() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let path = scratch.path("new");
    put_whole(&mut host, &path, b"new");
    let new = fs::metadata(&path).unwrap();
    let user = runner().account(false).unwrap().change_to.map_or(sys::effective_uid(), |user| user.uid);
    assert_ne!(new.uid(), 0);
    assert_eq!((new.uid(), new.mode() & 0o7777), (user, sys::usual_permissions()));

    let script = scratch.file("script", b"old");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o4755)).unwrap();
    let (mut old, mut was) = (File::open(&script).unwrap(), String::new());
    assert_eq!(put_whole(&mut host, &script, b"newer"), copied(5));
    // Whoever had it open still has the old one whole, so nothing was written into it.
    old.read_to_string(&mut was).unwrap();
    assert_eq!((was.as_str(), fs::read(&script).unwrap()), ("old", b"newer".to_vec()));
    assert_ne!(old.metadata().unwrap().ino(), fs::metadata(&script).unwrap().ino());
    assert_eq!(fs::metadata(&script).unwrap().mode() & 0o7777, 0o755);
}

#[test]
fn the_old_file_is_there_until_the_new_one_is_whole() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let path = scratch.file("file", b"old");
    let stream_id = put(&mut host, &path);
    host.send_data(stream_id, &some_bytes(MIB));
    assert_eq!(fs::read(&path).unwrap(), b"old");
    host.send(FrameType::Data, stream_id, &[]);
    assert_eq!(put_result(&mut host, stream_id), copied(MIB));
    assert_eq!(fs::read(&path).unwrap().len(), MIB);
}

#[test]
fn no_link_is_followed_and_each_is_named() {
    let (scratch, elsewhere, (mut host, _group)) = (Scratch::new(), Scratch::new(), host());
    let secret = elsewhere.file("secret", b"secret");
    symlink(&secret, scratch.path("link")).unwrap();
    symlink(elsewhere.path("nothing"), scratch.path("dangling")).unwrap();
    symlink(&elsewhere.0, scratch.path("folder")).unwrap();
    for (path, link) in [("link", "link"), ("folder/secret", "folder"), ("dangling", "dangling")] {
        let (path, link) = (scratch.path(path), scratch.path(link));
        let stream_id = get(&mut host, &path);
        let (file, result) = receive(&mut host, stream_id);
        assert_refused(&result, "symbolic link");
        assert_eq!((file, &result.skipped), (None, &vec![link.clone()]));
        let result = put_whole(&mut host, &path, b"overwritten");
        assert_refused(&result, "symbolic link");
        assert_eq!(result.skipped, [link]);
    }
    let result = put_whole(&mut host, &scratch.path("folder/new"), b"new");
    assert_eq!(result.skipped, [scratch.path("folder")]);
    assert_eq!((fs::read(&secret).unwrap(), elsewhere.names()), (b"secret".to_vec(), vec!["secret".into()]));
    assert_eq!(scratch.names(), ["dangling", "folder", "link"]);
}

#[test]
fn folders_arent_copied_yet() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    fs::create_dir(scratch.path("folder")).unwrap();
    for path in ["folder", "folder/", "folder/.", "not there/"] {
        let path = scratch.path(path);
        let stream_id = get(&mut host, &path);
        let (_, result) = receive(&mut host, stream_id);
        assert_refused(&result, "source is a directory; folder copy is not supported yet");
        let result = put_whole(&mut host, &path, b"x");
        assert_refused(&result, "destination is a directory; folder copy is not supported yet");
    }
    let stream_id = get(&mut host, "/");
    assert_refused(&receive(&mut host, stream_id).1, "folder copy is not supported yet");
    assert_eq!(fs::read_dir(scratch.path("folder")).unwrap().count(), 0);
}

#[test]
fn what_is_no_file_is_refused_at_once() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let pipe = scratch.path("pipe");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let _socket = std::os::unix::net::UnixListener::bind(scratch.path("socket")).unwrap();
    for path in [pipe, scratch.path("socket"), "/dev/null".to_owned()] {
        let begun = Instant::now();
        let stream_id = get(&mut host, &path);
        assert_refused(&receive(&mut host, stream_id).1, "only files are copied");
        assert_refused(&put_whole(&mut host, &path, b"x"), "only files are copied");
        assert!(begun.elapsed() < PATIENCE / 4, "it waited for the pipe's other end");
    }
    assert_eq!(scratch.names(), ["pipe", "socket"]);
}

#[test]
fn what_cant_be_opened_says_why_and_never_which() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let file = scratch.file("private-name", b"x");
    let not_a_folder = format!("{file}/below");
    // The agent could read the first if it opened it itself and were root.
    for (path, why) in [
        ("/etc/shadow", "Permission denied"),
        (&scratch.path("missing-name"), "source is not there"),
        (&scratch.path("missing-name/file"), "No such file"),
        (&not_a_folder, "not a folder"),
        ("/tmp/../etc/hostname", "a .. in it"),
        ("", "the path is empty"),
        ("/tmp/a\0b", "a zero byte"),
        (&"/x".repeat(3000), "too long"),
    ] {
        let stream_id = get(&mut host, path);
        let (_, result) = receive(&mut host, stream_id);
        assert_refused(&result, why);
        assert!(result.skipped.is_empty() && !result.message.unwrap().contains("name"));
    }
    let result = put_whole(&mut host, &scratch.path("missing-name/file"), b"x");
    assert_refused(&result, "No such file");
    assert_refused(&put_whole(&mut host, "/etc/guesthouse-copy", b"x"), "Permission denied");
}

/// A copy into the guest that has written something, and its unfinished file.
fn begin_put(host: &mut Host, scratch: &Scratch, path: &str) -> u32 {
    let stream_id = put(host, path);
    host.send_data(stream_id, &some_bytes(MIB));
    assert!(scratch.names().iter().any(|name| name.starts_with(".gh-cp-") && name.ends_with(".tmp")));
    stream_id
}

#[test]
fn a_cancel_leaves_the_old_file_and_nothing_else() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let old = scratch.file("old", b"old");
    for path in [old.clone(), scratch.path("new")] {
        let stream_id = begin_put(&mut host, &scratch, &path);
        host.cancel(stream_id);
        let begun = Instant::now();
        let result = put_result(&mut host, stream_id);
        assert_eq!((result.error, result.files), (Some(ExecError::Cancelled), 0), "{result:?}");
        assert!(begun.elapsed() < GOODBYE_FOR, "it had to be killed");
        // Already, and not only soon.
        assert_eq!(scratch.names(), ["old"]);
    }
    assert_eq!(fs::read(&old).unwrap(), b"old");
}

#[test]
fn a_cancel_right_after_the_end_gives_the_old_file_or_the_new_one_and_says_which() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let (path, bytes) = (scratch.path("file"), some_bytes(100_000));
    for _ in 0..20 {
        fs::write(&path, b"old").unwrap();
        let stream_id = put(&mut host, &path);
        host.send_data(stream_id, &bytes);
        host.send(FrameType::Data, stream_id, &[]);
        host.cancel(stream_id);
        let is_new = put_result(&mut host, stream_id).error.is_none();
        assert!(fs::read(&path).unwrap() == if is_new { &bytes[..] } else { b"old" });
        assert_eq!(scratch.names(), ["file"]);
    }
}

#[test]
fn a_host_that_goes_or_starts_over_leaves_the_old_file_and_nothing_else() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let old = scratch.file("old", b"old");
    begin_put(&mut host, &scratch, &old);
    host.connect();
    // The answer to the new session only comes once the old one's work is over.
    assert_eq!(scratch.names(), ["old"]);
    begin_put(&mut host, &scratch, &old);
    host.hang_up().unwrap();
    assert_eq!(scratch.names(), ["old"]);
    assert_eq!(fs::read(&old).unwrap(), b"old");
}

#[test]
fn a_copy_that_is_cancelled_while_its_reader_stands_still_ends_and_says_no_end_of_the_file() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let path = scratch.file("big", &some_bytes(4 * MIB));
    let stream_id = get(&mut host, &path);
    let mut left = INITIAL_CREDIT as usize;
    while left > 0 {
        match host.next_event() {
            ClientEvent::Data { bytes, .. } => left -= bytes.len(),
            event => panic!("this is no piece of the file: {event:?}"),
        }
    }
    host.cancel(stream_id);
    // `receive` would take an end of the file for a mistake.
    assert_eq!(receive(&mut host, stream_id).1.error, Some(ExecError::Cancelled));
}

#[test]
fn a_command_isnt_held_up_by_a_copy_whose_reader_stands_still() {
    if !can_make_groups() {
        return;
    }
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let path = scratch.file("big", &some_bytes(4 * MIB));
    let copy = get(&mut host, &path);
    let mut left = INITIAL_CREDIT as usize;
    while left > 0 {
        match host.next_event() {
            ClientEvent::Data { bytes, .. } => left -= bytes.len(),
            event => panic!("this is no piece of the file: {event:?}"),
        }
    }
    let begun = Instant::now();
    let command = host.open(&OpenKind::Exec(exec_open("echo", &["at once"])));
    let (said, result) = host.finish_exec(command);
    assert_eq!((said.stdout, result.exit_code), (b"at once\n".to_vec(), Some(0)));
    assert!(begun.elapsed() < Duration::from_secs(2));
    // And the copy goes on where it was.
    host.grant(copy, INITIAL_CREDIT as usize);
    let (file, result) = receive(&mut host, copy);
    assert_eq!(result, copied(4 * MIB));
    assert_eq!(file.unwrap().len(), 4 * MIB - INITIAL_CREDIT as usize);
}

#[test]
fn the_host_can_have_as_many_copies_at_once_as_there_are_places() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let bytes = some_bytes(200_000);
    for _ in 0..5 {
        let paths = ["a", "b", "c", "d"].map(|name| scratch.path(name));
        let streams = paths.clone().map(|path| put(&mut host, &path));
        for stream_id in streams {
            // Within the first credit, so none of them has to be waited for.
            host.send_data(stream_id, &bytes);
            host.send(FrameType::Data, stream_id, &[]);
        }
        let mut done = 0;
        while done < streams.len() {
            match host.next_event() {
                ClientEvent::Credit { .. } => {}
                ClientEvent::Result { result: ResultPayload::Cp(result), .. } => {
                    assert_eq!(result, copied(bytes.len()));
                    done += 1;
                }
                event => panic!("this is no word on a copy: {event:?}"),
            }
        }
        assert!(paths.iter().all(|path| fs::read(path).unwrap() == bytes));
        assert_eq!(scratch.names(), ["a", "b", "c", "d"]);
    }
}

/// The processes that have an unfinished file in this folder open. The agent, which is this test's own, has
/// only the folder and would be one too many here.
fn workers_with(scratch: &Scratch) -> Vec<String> {
    let is_unfinished = |file: &Path| {
        let name = file.file_name().and_then(|name| name.to_str());
        file.starts_with(&scratch.0) && name.is_some_and(|name| name.starts_with(".gh-cp-"))
    };
    let processes = fs::read_dir("/proc").unwrap().flatten().filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        // Not the links to one's own.
        name.parse::<u32>().ok()?;
        let mut files = fs::read_dir(entry.path().join("fd")).ok()?.flatten();
        files.any(|file| fs::read_link(file.path()).is_ok_and(|file| is_unfinished(&file))).then_some(name)
    });
    processes.collect()
}

fn signal(what: &str, process: &str) {
    assert!(Command::new("kill").args([what, process]).status().unwrap().success());
}

/// Stops a process, and waits until none of its threads runs, which is a moment after it was told to.
fn stop(process: &str) {
    signal("-STOP", process);
    let is_stopped = |thread: fs::DirEntry| {
        let about = fs::read_to_string(thread.path().join("stat")).unwrap();
        // The state is what comes after the name, which is in brackets.
        about.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('T'))
    };
    let until = Instant::now() + PATIENCE;
    while !fs::read_dir(format!("/proc/{process}/task")).unwrap().flatten().all(is_stopped) {
        assert!(Instant::now() < until, "it goes on");
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_process_that_doesnt_clean_up_is_killed_and_cleaned_up_after() {
    if !can_make_groups() {
        return;
    }
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    let old = scratch.file("old", b"old");
    let stream_id = begin_put(&mut host, &scratch, &old);
    let [worker] = &workers_with(&scratch)[..] else { panic!("not one process has the file open") };
    stop(worker);
    host.cancel(stream_id);
    let begun = Instant::now();
    let result = put_result(&mut host, stream_id);
    assert_eq!((result.error, result.message.as_deref()), (Some(ExecError::Cancelled), Some(CANCELLED)));
    // The host doesn't wait for longer.
    let took = begun.elapsed();
    assert!((GOODBYE_FOR..Duration::from_secs(3)).contains(&took), "{took:?}");
    assert_eq!(scratch.names(), ["old"]);

    // One that is gone by itself, as when the kernel needs its memory.
    let stream_id = begin_put(&mut host, &scratch, &old);
    let [worker] = &workers_with(&scratch)[..] else { panic!("not one process has the file open") };
    // It doesn't go for this one, as it has to clean up when the guest shuts down.
    signal("-TERM", worker);
    host.send_data(stream_id, &some_bytes(MIB));
    signal("-KILL", worker);
    let result = put_result(&mut host, stream_id);
    assert_eq!((result.error, result.message.as_deref()), (Some(ExecError::ConnectionLost), Some(NO_WORD)));
    assert_eq!(scratch.names(), ["old"]);
    assert_eq!(fs::read(&old).unwrap(), b"old");
}

/// Reads to the connection's end. Only CREDITs may come before it.
fn assert_ends_without_a_result(host: &mut Host) {
    while let Some(event) = host.next_event_or_end() {
        assert!(matches!(event, ClientEvent::Credit { .. }), "{event:?}");
    }
}

#[test]
fn a_process_that_is_gone_late_is_cleaned_up_after_and_only_then_is_there_a_result() {
    let (scratch, pretend) = (Scratch::new(), Pretend::new(false));
    let (mut host, old) = (host_in(&pretend), scratch.file("old", b"old"));
    let stream_id = begin_put(&mut host, &scratch, &old);
    let [worker] = &workers_with(&scratch)[..] else { panic!("not one process has the file open") };
    pretend.set_populated(true);
    signal("-KILL", worker);
    let begun = Instant::now();
    let result = thread::scope(|scope| {
        scope.spawn(|| {
            // Later than the first try to end it, and within the next.
            thread::sleep(KILL_FOR + Duration::from_secs(1));
            // Nobody cleans up as long as the copy's own process may still write.
            assert_eq!(scratch.names().len(), 2, "{:?}", scratch.names());
            pretend.set_populated(false);
        });
        put_result(&mut host, stream_id)
    });
    assert!(begun.elapsed() > KILL_FOR + Duration::from_secs(1), "the RESULT came too early");
    // Nothing is said of a file left behind.
    assert_eq!((result.error, result.message.as_deref()), (Some(ExecError::ConnectionLost), Some(NO_WORD)));
    assert_eq!(scratch.names(), ["old"]);
    assert_eq!(fs::read(&old).unwrap(), b"old");
    // The connection goes on.
    assert_eq!(put_whole(&mut host, &old, b"new"), copied(3));
}

#[test]
fn a_copy_that_cant_be_ended_ends_the_connection_and_has_no_result() {
    let (scratch, pretend) = (Scratch::new(), Pretend::new(true));
    let (mut host, path) = (host_in(&pretend), scratch.file("file", b"old"));
    // Its process says how it ended, which doesn't count as long as it may still be there.
    let stream_id = put(&mut host, &path);
    host.send_data(stream_id, b"new");
    host.send(FrameType::Data, stream_id, &[]);
    assert_ends_without_a_result(&mut host);
    // It has its place until it is gone, and the agent goes on that long.
    assert!(!host.has_agent_ended());
    pretend.set_populated(false);
    let ended = host.agent_end().unwrap_err();
    assert_eq!(ended.to_string(), "a command's processes can't be ended");
}

#[test]
fn a_cleanup_that_cant_be_ended_ends_the_connection_and_has_no_result() {
    let (scratch, pretend) = (Scratch::new(), Pretend::stuck_from_the_second_on());
    let (mut host, path) = (host_in(&pretend), scratch.file("file", b"old"));
    let stream_id = begin_put(&mut host, &scratch, &path);
    host.cancel(stream_id);
    assert_ends_without_a_result(&mut host);
    assert!(!host.has_agent_ended());
    pretend.set_populated(false);
    assert!(host.agent_end().is_err());
    scratch.wait_until_clean();
    assert_eq!(fs::read(&path).unwrap(), b"old");
}

/// A folder in the scratch one that the copies' user may do that much in.
fn make_folder(scratch: &Scratch, name: &str, mode: u32) {
    let folder = scratch.path(name);
    if !fs::exists(&folder).unwrap() {
        fs::create_dir(&folder).unwrap();
    }
    fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
}

fn count(scratch: &Scratch, folder: &str) -> usize {
    fs::read_dir(scratch.path(folder)).unwrap().count()
}

#[test]
fn an_unfinished_file_is_removed_from_its_folder_wherever_that_is_by_then() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    // Its process is killed, and one time it is stopped and has to be.
    for is_cancelled in [false, true] {
        if is_cancelled && !can_make_groups() {
            continue;
        }
        make_folder(&scratch, "dir", 0o777);
        let stream_id = put(&mut host, &scratch.path("dir/file"));
        host.send_data(stream_id, &some_bytes(MIB));
        assert_eq!(count(&scratch, "dir"), 1);
        let workers = workers_with(&scratch);
        let [worker] = &workers[..] else { panic!("not one process has the file open") };
        fs::rename(scratch.path("dir"), scratch.path("dir_moved")).unwrap();
        // Another folder has the path now, and there is no unfinished file in it.
        make_folder(&scratch, "dir", 0o777);
        assert_eq!(count(&scratch, "dir_moved"), 1);
        let (error, message) = if is_cancelled {
            stop(worker);
            host.cancel(stream_id);
            (ExecError::Cancelled, CANCELLED)
        } else {
            signal("-KILL", worker);
            (ExecError::ConnectionLost, NO_WORD)
        };
        let result = put_result(&mut host, stream_id);
        assert_eq!((result.error, result.message.as_deref()), (Some(error), Some(message)));
        assert_eq!((count(&scratch, "dir_moved"), count(&scratch, "dir")), (0, 0));
        fs::remove_dir(scratch.path("dir_moved")).unwrap();
    }
}

#[test]
fn a_file_that_cant_be_removed_is_told_and_one_that_never_was_isnt() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host());
    make_folder(&scratch, "folder", 0o777);
    let stream_id = put(&mut host, &scratch.path("folder/file"));
    host.send_data(stream_id, &some_bytes(MIB));
    assert_eq!(count(&scratch, "folder"), 1);
    let workers = workers_with(&scratch);
    let [worker] = &workers[..] else { panic!("not one process has the file open") };
    // Nobody but root may remove anything from it now, and the second process isn't root.
    make_folder(&scratch, "folder", 0o555);
    signal("-KILL", worker);
    let result = put_result(&mut host, stream_id);
    assert_eq!(result.error, Some(ExecError::ConnectionLost));
    assert_eq!(result.message, Some(format!("{NO_WORD}, and {LEFT_BEHIND}")));
    assert_eq!(count(&scratch, "folder"), 1);
    // Nor may it make one there, which is no reason to say that one is left.
    let message = put_whole(&mut host, &scratch.path("folder/other"), b"x").message.unwrap();
    assert!(message.contains("no file can be made") && !message.contains(LEFT_BEHIND), "{message}");
    make_folder(&scratch, "folder", 0o777);
    make_folder(&scratch, "moved", 0o777);
    // Nor has a copy such a note that didn't get as far as a folder.
    for path in ["folder/file/below", "moved/", "moved/../file", ""] {
        let path = if path.is_empty() { String::new() } else { scratch.path(path) };
        let message = put_whole(&mut host, &path, b"x").message.unwrap();
        assert!(!message.contains(LEFT_BEHIND), "{message}");
    }
}

/// A copy's process that was asked to write this file and has no answer to the folder that it gave.
fn worker_that_waits(pretend: &Pretend, path: String, temporary: &str) -> Worker {
    let (account, group) = (runner().account(false).unwrap(), pretend.opener()());
    let control = Arc::new(Control::new().unwrap());
    let mut worker = Worker::start(copy_worker::COPY, temporary, &account, &group, control).unwrap();
    let open =
        encode_open(&OpenKind::CpPut(CpPutOpen { path, size_hint: None, mode: None, recursive: false }))
            .unwrap();
    worker.socket.write_all(&encode_frame(FrameType::Open, STREAM, &open).unwrap()).unwrap();
    let (until, mut piece, mut has_come) = (Instant::now() + PATIENCE, [0; 64], false);
    while !has_come {
        assert!(Instant::now() < until, "{:?}", worker.child.state());
        let heard = worker.read(&mut piece, |kind, payload| {
            has_come = kind == FrameType::Open && payload.is_empty();
            has_come
        });
        match heard {
            Heard::Something => {}
            Heard::Nothing => thread::sleep(Duration::from_millis(5)),
            Heard::End => panic!("it gave no folder"),
        }
    }
    worker
}

#[test]
fn no_file_is_made_before_the_agent_has_its_folder() {
    use std::os::fd::AsRawFd;
    let (scratch, pretend) = (Scratch::new(), Pretend::new(false));
    make_folder(&scratch, "folder", 0o777);
    // It goes with the wrong answer, and without one.
    for answer in [Some(data(b"some of it")), None] {
        let mut worker = worker_that_waits(&pretend, scratch.path("folder/file"), ".gh-cp-01.tmp");
        let folder = worker.folder.as_ref().unwrap();
        let is = fs::read_link(format!("/proc/self/fd/{}", folder.as_raw_fd())).unwrap();
        assert_eq!(is, scratch.0.join("folder"));
        thread::sleep(Duration::from_millis(100));
        assert!(worker.child.is_alive());
        assert_eq!(count(&scratch, "folder"), 0);
        match answer {
            Some(answer) => worker.socket.write_all(&answer).unwrap(),
            None => worker.socket.shutdown(Shutdown::Write).unwrap(),
        }
        let until = Instant::now() + PATIENCE;
        while worker.child.is_alive() {
            assert!(Instant::now() < until);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(count(&scratch, "folder"), 0);
    }
}

#[test]
fn a_copys_process_cleans_up_by_itself_when_its_agent_is_gone() {
    let (scratch, pretend) = (Scratch::new(), Pretend::new(false));
    let name = temporary_name().unwrap();
    let mut worker = worker_that_waits(&pretend, scratch.path("file"), &name);
    worker.socket.write_all(&empty_open()).unwrap();
    worker.socket.write_all(&data(b"some of it")).unwrap();
    let until = Instant::now() + PATIENCE;
    while scratch.names() != [name.clone()] {
        assert!(Instant::now() < until, "{:?}", worker.child.state());
        thread::sleep(Duration::from_millis(5));
    }
    drop(worker);
    scratch.wait_until_clean();
    assert!(scratch.names().is_empty());
}

#[test]
fn without_a_cgroup_nothing_is_copied() {
    let scratch = Scratch::new();
    let runner = Runner::new(Some("/sys/fs/cgroup/no-such-group".into()), None);
    let mut host = Host::for_all(1, move |ticket, open| runner.serve_any(ticket, &open));
    assert_refused(&put_whole(&mut host, &scratch.path("file"), b"x"), "cgroup");
    assert!(scratch.names().is_empty());
}

#[test]
fn an_unfinished_files_name_is_a_new_one_each_time() {
    let names = [0; 2].map(|_| temporary_name().unwrap());
    assert_ne!(names[0], names[1]);
    assert!(names[0].starts_with(".gh-cp-") && names[0].len() == ".gh-cp-.tmp".len() + 32);
    assert!(Path::new(&names[0]).file_name().is_some_and(|name| name == names[0].as_str()));
}

#[path = "copy_v2_tests.rs"]
mod v2;

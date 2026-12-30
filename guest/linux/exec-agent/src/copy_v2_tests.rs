//! Real copies for a host that speaks version 2, and a command beside them.

use super::*;
use crate::test_host_v2::HostV2;

const WINDOW: u32 = 256 * 1024;
/// The smallest that there is, which takes just one frame of the biggest size.
const LEAST_WINDOW: u32 = 65_536;

/// The broker, and the pretend cgroup if there is no real one.
fn host_v2(window: u32) -> (HostV2, Option<Pretend>) {
    let (runner, pretend) = (runner(), (!can_make_groups()).then(|| Pretend::new(false)));
    let group = pretend.as_ref().map(Pretend::opener);
    let mut host = HostV2::with_agent(4, move |ticket, open| match (&group, &open) {
        (None, open) => runner.serve_any(ticket, open),
        (Some(group), OpenKind::Exec(open)) => {
            runner.serve_in(Ok(group()), ticket, open, Instant::now());
        }
        (Some(group), open) => serve(&runner, Ok(group()), ticket, open),
    })
    .0;
    assert_eq!(host.connect(32, window).initial_window, window);
    (host, pretend)
}

fn put_with(path: &str, mode: Option<u32>) -> OpenKind {
    OpenKind::CpPut(CpPutOpen { path: path.to_owned(), size_hint: None, mode, recursive: false })
}

fn get_of(path: &str) -> OpenKind {
    OpenKind::CpGet(CpOpen { path: path.to_owned(), recursive: false })
}

#[test]
fn files_longer_than_any_window_go_in_and_come_out_through_each() {
    let scratch = Scratch::new();
    for window in [LEAST_WINDOW, LEAST_WINDOW + 1, 100_000, WINDOW] {
        let (mut host, _group) = host_v2(window);
        let (path, bytes) = (scratch.path("file"), some_bytes(5 * WINDOW as usize + 7));
        host.open_with_file(1, &put_with(&path, None), bytes.clone());
        assert_eq!(host.finish(1).cp_result(), copied(bytes.len()));
        assert!(fs::read(&path).unwrap() == bytes, "other bytes went in with a window of {window}");
        host.open(1, &get_of(&path));
        let said = host.finish(1);
        assert_eq!((said.is_whole, said.cp_result()), (true, copied(bytes.len())));
        assert!(said.file == bytes, "other bytes came out with a window of {window}");
    }
}

#[test]
fn a_file_has_the_mode_that_was_asked_for_and_never_the_three_bits_above_it() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host_v2(WINDOW));
    // The usual umask would take the write bits out of some of these.
    for (asked, given) in [
        (0o6755, 0o755),
        (0o1755, 0o755),
        (0o7777, 0o777),
        (0o4711, 0o711),
        (0o2666, 0o666),
        (0o600, 0o600),
        (0o400, 0o400),
        (0o100_644, 0o644),
        (u32::MAX, 0o777),
    ] {
        let new = scratch.path(&format!("new-{asked:o}"));
        let old = scratch.file(&format!("old-{asked:o}"), b"old");
        fs::set_permissions(&old, fs::Permissions::from_mode(0o4750)).unwrap();
        for path in [new, old] {
            host.open_with_file(1, &put_with(&path, Some(asked)), b"new".to_vec());
            assert_eq!(host.finish(1).cp_result(), copied(3));
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, given, "{asked:o} for {path}");
        }
    }
    // Without one, it is as it was in version 1.
    let (new, old) = (scratch.path("new"), scratch.file("old", b"old"));
    fs::set_permissions(&old, fs::Permissions::from_mode(0o4750)).unwrap();
    for (path, given) in [(new, sys::usual_permissions()), (old, 0o750)] {
        host.open_with_file(1, &put_with(&path, None), b"new".to_vec());
        assert_eq!(host.finish(1).cp_result(), copied(3));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, given);
    }
}

#[test]
fn a_command_and_copies_both_ways_run_at_once() {
    for window in [LEAST_WINDOW, WINDOW] {
        let (scratch, (mut host, _group)) = (Scratch::new(), host_v2(window));
        let (goes_in, comes_out) = (some_bytes(3 * MIB + 1), some_bytes(2 * MIB + 3));
        let (new, old) = (scratch.path("new"), scratch.file("old", &comes_out));
        // Until all of them are open, none has more than its first window.
        host.open(3, &get_of(&old));
        let script = "head -c 1000003 /dev/zero; echo done >&2; exit 5";
        host.open(2, &OpenKind::Exec(exec_open("sh", &["-c", script])));
        host.open_with_file(1, &put_with(&new, Some(0o640)), goes_in.clone());
        let [copied_in, command, copied_out] = [1, 2, 3].map(|stream_id| host.finish(stream_id));
        assert_eq!(command.exec_result().exit_code, Some(5));
        assert_eq!(copied_in.cp_result(), copied(goes_in.len()));
        assert!(fs::read(&new).unwrap() == goes_in);
        assert_eq!((copied_out.is_whole, copied_out.cp_result()), (true, copied(comes_out.len())));
        assert!(copied_out.file == comes_out);
        assert_eq!((command.stdout.len(), command.stderr), (1_000_003, b"done\n".to_vec()));
    }
}

#[test]
fn a_cancel_or_a_new_session_leaves_the_old_file_and_nothing_else() {
    let (scratch, (mut host, _group)) = (Scratch::new(), host_v2(WINDOW));
    let old = scratch.file("old", b"old");
    for is_cancelled in [true, false] {
        host.open(1, &put_with(&old, Some(0o777)));
        host.send(FrameType::Data, 1, b"some of it");
        let until = Instant::now() + PATIENCE;
        while scratch.names().len() < 2 {
            assert!(Instant::now() < until, "it makes no file");
            thread::sleep(Duration::from_millis(5));
        }
        if is_cancelled {
            host.cancel(1);
            assert_eq!(host.finish(1).cp_result().error, Some(ExecError::Cancelled));
        } else {
            // The answer only comes once the old session's work is over.
            host.connect(32, WINDOW);
        }
        assert_eq!((scratch.names(), fs::read(&old).unwrap()), (vec!["old".to_owned()], b"old".to_vec()));
    }
    host.open_with_file(1, &put_with(&old, None), b"new".to_vec());
    assert_eq!(host.finish(1).cp_result(), copied(3));
}

use super::*;
use guesthouse_guest_exec::INITIAL_CREDIT;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

fn frame(kind: FrameType, payload: &[u8]) -> Frame {
    Frame { kind, stream_id: 1, payload: payload.to_vec() }
}

fn credit(bytes: u32) -> Frame {
    frame(FrameType::Credit, &CreditPayload(bytes).encode())
}

#[test]
fn a_path_is_taken_apart_with_slashes_of_either_kind() {
    let found = |path| {
        let Names { drive, names } = names(path, Side::Source).unwrap();
        (drive, names.into_iter().map(|(name, end)| (name, &path[..end])).collect::<Vec<_>>())
    };
    assert_eq!(found(r"C:\a\é b"), (Some('C'), vec![("a", r"C:\a"), ("é b", r"C:\a\é b")]));
    assert_eq!(found(r"d:/a//.\b"), (Some('d'), vec![("a", "d:/a"), ("b", r"d:/a//.\b")]));
    assert_eq!(found(r"Desktop\a.txt"), (None, vec![("Desktop", "Desktop"), ("a.txt", r"Desktop\a.txt")]));
}

#[test]
fn a_path_that_leads_elsewhere_is_refused() {
    for (path, why) in [
        ("", "the path is empty"),
        ("C:file", "no slash after it"),
        (r"\file", "has no drive"),
        (r"\\server\share\file", "has no drive"),
        (r"\\?\C:\file", "has no drive"),
        (r"\\.\PhysicalDrive0", "has no drive"),
        ("//./pipe/x", "has no drive"),
        (r"C:\a\..\b", ".. in it"),
        (r"..\b", ".. in it"),
        (r"C:\file.txt:hidden", "a colon"),
        (r"C:\file.txt::$DATA", "a colon"),
        (r"C:\folder:x\file", "a colon"),
        (r"C:\NUL", "devices"),
        (r"C:\a\com1.txt", "devices"),
        (r"C:\aux\file", "devices"),
        (r"C:\file.", "a dot or a space"),
        (r"C:\file ", "a dot or a space"),
        ("C:\\a\0b", "a control character"),
    ] {
        let refusal = names(path, Side::Destination).unwrap_err();
        assert!(refusal.message.contains(why) && refusal.skipped.is_empty(), "{path:?}: {refusal:?}");
    }
    assert!(names(&format!("C:{}", r"\x".repeat(MOST_PATH_BYTES / 2)), Side::Source).is_err());
}

#[test]
fn only_an_unfinished_files_name_is_one() {
    assert!(is_temporary_name(&temporary_name("0123456789abcdef0123456789abcdef")));
    for other in [
        "",
        "file",
        ".gh-cp-.tmp",
        ".gh-cp-01",
        "01.tmp",
        "x.gh-cp-01.tmp",
        ".gh-cp-01.tmp.txt",
        r".gh-cp-..\01.tmp",
        ".gh-cp-01/02.tmp",
        ".gh-cp-01:02.tmp",
        ".gh-cp-01.tmp\0",
    ] {
        assert!(!is_temporary_name(other), "{other:?}");
    }
}

#[test]
fn a_file_that_cant_be_given_its_place_is_to_be_deleted_again_at_once() {
    let failed = || Err(io::Error::other("somebody has it open"));
    // Whether each step goes well, and what the file is marked as then, in order.
    for (is_unmarked, is_renamed, marks) in
        [(true, true, &[false][..]), (true, false, &[false, true]), (false, true, &[false, true])]
    {
        let (mut marked, mut renamed) = (Vec::new(), false);
        let mark = |is_deleted| {
            marked.push(is_deleted);
            if is_deleted || is_unmarked { Ok(()) } else { failed() }
        };
        let placed = put_in_place(mark, || {
            renamed = true;
            if is_renamed { Ok(()) } else { failed() }
        });
        assert_eq!((placed.is_ok(), renamed), (is_unmarked && is_renamed, is_unmarked));
        assert_eq!(marked, marks);
    }
}

#[test]
fn a_folder_is_refused_as_one() {
    for path in ["C:", r"C:\", "C:/a/", r"C:\a\", r"C:\a\.", r"C:\a\..", ".", "..", "a/"] {
        let refusal = names(path, Side::Destination).unwrap_err();
        assert_eq!(refusal.message, "destination is a directory; folder copy is not supported yet", "{path}");
    }
}

#[test]
fn a_folders_path_is_taken_apart_and_may_end_with_a_slash() {
    let found = |path, side| {
        let Names { drive, names } = dir_names(path, side).unwrap();
        (drive, names.into_iter().map(|(name, end)| (name, &path[..end])).collect::<Vec<_>>())
    };
    for side in [Side::Source, Side::Destination] {
        for path in [r"C:\work\dir", r"C:\work\dir\", "C:/work/dir", "C:/work/dir//", r"C:\work/.\dir\."] {
            let (drive, names) = found(path, side);
            assert_eq!(drive, Some('C'), "{path}");
            assert_eq!(names.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["work", "dir"], "{path}");
            assert!(names[1].1.ends_with("dir"), "{path}");
        }
        assert_eq!(found(r"Desktop\a\", side), (None, vec![("Desktop", "Desktop"), ("a", r"Desktop\a")]));
        assert_eq!(found("é b", side), (None, vec![("é b", "é b")]));
    }
    // What has no name can be read, and can't be made.
    for (path, drive) in [(r"C:\", Some('C')), ("d:/", Some('d')), (".", None), ("./", None)] {
        assert_eq!(found(path, Side::Source), (drive, Vec::new()), "{path}");
        let refusal = dir_names(path, Side::Destination).unwrap_err();
        assert!(refusal.message.contains("a name of its own"), "{path}: {refusal:?}");
    }
}

#[test]
fn a_folders_path_that_leads_elsewhere_or_that_windows_has_no_name_for_is_refused() {
    let long = format!(r"C:\{}", "x".repeat(256));
    for (path, why) in [
        ("", "the path is empty"),
        ("C:", "no slash after it"),
        ("C:dir", "no slash after it"),
        (r"\dir", "has no drive"),
        ("/", "has no drive"),
        (r"\\server\share\dir", "has no drive"),
        (r"\\?\C:\dir", "has no drive"),
        ("..", ".. in it"),
        (r"C:\a\..", ".. in it"),
        (r"C:\a\..\b\", ".. in it"),
        (r"C:\dir:stream", "a colon"),
        (r"C:\dir::$INDEX_ALLOCATION\a", "a colon"),
        (r"C:\CON", "devices"),
        (r"C:\nul\dir", "devices"),
        (r"C:\a\COM1.d\", "devices"),
        (r"C:\LPT³", "devices"),
        (r"C:\dir.", "a dot or a space"),
        (r"C:\dir \", "a dot or a space"),
        ("C:\\a\nb", "a control character"),
        (r"C:\a<b", "does not allow"),
        (r"C:\a>b", "does not allow"),
        (r"C:\a|b\c", "does not allow"),
        (r"C:\what?", "does not allow"),
        (r"C:\*", "does not allow"),
        ("C:\\a\"b", "does not allow"),
        (&long, "longer than 255"),
    ] {
        for side in [Side::Source, Side::Destination] {
            let refusal = dir_names(path, side).unwrap_err();
            assert!(refusal.message.contains(why) && refusal.skipped.is_empty(), "{path:?}: {refusal:?}");
        }
    }
    for (path, why) in [
        ("..", ".. in it"),
        (r"C:\a\..", ".. in it"),
        (r"C:\a\..\b", ".. in it"),
        (r"C:\dir:stream", "a colon"),
        (r"C:\CON", "devices"),
        (r"C:\dir.", "a dot or a space"),
        ("C:\\a\nb", "a control character"),
        (r"C:\a<b", "does not allow"),
        (&long, "longer than 255"),
    ] {
        for side in [Side::Source, Side::Destination] {
            let refusal = dir_names(path, side).unwrap_err();
            assert!(refusal.message.contains(why), "{path:?}: {refusal:?}");
            assert_eq!(
                refusal.failure_kind,
                Some(guesthouse_guest_exec::CpFailureKind::PolicyDenied),
                "{path:?} ({side:?}): {refusal:?}"
            );
        }
    }
    assert!(dir_names(&format!("C:{}", r"\x".repeat(MOST_PATH_BYTES / 2)), Side::Source).is_err());
}

#[test]
fn a_result_says_how_many_files_were_copied() {
    for (outcome, files, bytes) in [
        (CopyOutcome::one_file(7), 1, 7),
        (CopyOutcome::one_file(0), 1, 0),
        (CopyOutcome { files: 3, bytes: 9 }, 3, 9),
        // As of an empty folder.
        (CopyOutcome::default(), 0, 0),
    ] {
        let whole = CpResultPayload { files, bytes, ..Default::default() };
        assert_eq!(result_of(Ok(outcome)), Some(whole));
    }
}

#[test]
fn a_result_has_room_for_the_longest_path() {
    let path = format!(r"C:\{}", r"\".repeat(MOST_PATH_BYTES - 3));
    let result = result_of(Err(Refusal::link("a folder of the path", &path).into())).unwrap();
    assert_eq!(result.skipped, [path]);
    guesthouse_guest_exec::ResultPayload::Cp(result).encode().unwrap();
}

#[test]
fn a_file_is_sent_as_credit_comes_and_never_beyond_it() {
    let bytes: Vec<u8> = (0..INITIAL_CREDIT as usize * 2 + 7).map(|number| (number % 251) as u8).collect();
    let (talk, (say, said)) = (Talk::default(), mpsc::channel());
    thread::scope(|scope| {
        let sending = scope.spawn(|| {
            send_file(&talk, &bytes[..], |kind, piece| {
                assert_eq!(kind, FrameType::Data);
                say.send(piece.to_vec()).is_ok()
            })
        });
        let (mut came, mut given) = (Vec::new(), INITIAL_CREDIT as usize);
        while came.len() < bytes.len() {
            while came.len() < given.min(bytes.len()) {
                let piece = said.recv_timeout(Duration::from_secs(20)).unwrap();
                assert!((1..=MAX_PAYLOAD_LEN).contains(&piece.len()));
                came.extend(piece);
            }
            assert!(came.len() <= given);
            given += 100_000;
            assert!(talk.hear(&credit(100_000)));
        }
        assert_eq!(sending.join().unwrap(), Ok(bytes.len() as u64));
        assert!(came == bytes);
    });
    assert_eq!(send_file(&Talk::default(), &b""[..], |_, _| panic!("there is nothing to say")), Ok(0));
}

#[test]
fn a_copy_keeps_to_the_window_the_agent_said_both_ways() {
    let talk = Talk::with_window(100_000);
    let mut sent = 0;
    let sending = send_file(&talk, &[b'x'; 300_000][..], |_, piece| {
        sent += piece.len();
        if sent == 100_000 {
            // It would wait for credit from here on.
            talk.unheard();
        }
        true
    });
    assert_eq!((sending, sent), (Err(Failure::Unheard), 100_000));

    let talk = Talk::with_window(100_000);
    assert!(talk.hear(&frame(FrameType::Data, &[b'x'; 60_000])));
    assert!(!talk.hear(&frame(FrameType::Data, &[b'x'; 40_001])));
}

#[test]
fn a_file_that_cant_be_read_to_its_end_is_broken_off() {
    struct Failing(u32);
    impl Read for Failing {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0 += 1;
            match self.0 {
                1 => Err(ErrorKind::Interrupted.into()),
                2 => Ok(buffer.len()),
                _ => Err(io::Error::other("the disk is gone")),
            }
        }
    }
    let broken = send_file(&Talk::default(), Failing(0), |_, _| true);
    assert!(matches!(&broken, Err(Failure::Broken(why)) if why.contains("the disk is gone")));
    let result = result_of(broken.map(CopyOutcome::one_file)).unwrap();
    assert_eq!((result.error, result.files, result.bytes), (Some(ExecError::ConnectionLost), 0, 0));
}

#[test]
fn a_file_is_taken_and_each_piece_gets_credit_once_it_is_written() {
    let talk = Talk::default();
    let (mut written, mut given) = (Vec::new(), 0);
    let piece = vec![b'x'; MAX_PAYLOAD_LEN];
    for _ in 0..INITIAL_CREDIT as usize / MAX_PAYLOAD_LEN {
        assert!(talk.hear(&frame(FrameType::Data, &piece)));
    }
    assert!(talk.hear(&frame(FrameType::Data, b"")));
    let write = |piece: &[u8]| {
        written.extend_from_slice(piece);
        Ok(())
    };
    let taken = take_file(&talk, write, |kind, payload| {
        assert_eq!(kind, FrameType::Credit);
        given += CreditPayload::decode(payload).unwrap().0;
        true
    });
    assert_eq!((taken, written.len(), given), (Ok(()), INITIAL_CREDIT as usize, INITIAL_CREDIT));

    let talk = Talk::default();
    assert!(talk.hear(&frame(FrameType::Data, b"x")));
    let full = take_file(&talk, |_| Err(io::Error::other("the disk is full")), |_, _| panic!("no credit"));
    assert!(matches!(full, Err(Failure::Refused(refusal)) if refusal.message.contains("the disk is full")));
}

#[test]
fn an_agent_that_breaks_the_rules_is_not_heard_any_more() {
    let piece = vec![b'x'; MAX_PAYLOAD_LEN];
    let too_much = Talk::default();
    while too_much.hear(&frame(FrameType::Data, &piece)) {}
    for kind in [FrameType::Result, FrameType::Stdout] {
        assert!(!Talk::default().hear(&frame(kind, b"")));
    }
    // It says once that it has the folder.
    let told = Talk::default();
    assert!(told.hear(&frame(FrameType::Open, b"")));
    assert!(!told.hear(&frame(FrameType::Open, b"")));
    assert!(!Talk::default().hear(&credit(0)));
    assert_eq!(too_much.goes_on(), Err(Failure::Unheard));
    assert_eq!(result_of(Err(Failure::Unheard)), None);
}

#[test]
fn a_cancel_ends_every_wait() {
    for (end, failure) in [
        ((|talk| assert!(talk.hear(&frame(FrameType::Cancel, b"")))) as fn(&Talk), Failure::Cancelled),
        (Talk::unheard, Failure::Unheard),
    ] {
        let talk = Talk::default();
        thread::scope(|scope| {
            let taking = scope.spawn(|| take_file(&talk, |_| Ok(()), |_, _| true));
            let sending = scope.spawn(|| send_file(&talk, io::repeat(0), |_, _| true).map(|_| ()));
            thread::sleep(Duration::from_millis(50));
            assert!(!taking.is_finished() && !sending.is_finished());
            end(&talk);
            for waited in [taking.join().unwrap(), sending.join().unwrap()] {
                assert_eq!(waited.as_ref(), Err(&failure));
            }
        });
    }
    let cancelled = result_of(Err(Failure::Cancelled)).unwrap();
    assert_eq!(
        (cancelled.error, cancelled.message.as_deref()),
        (Some(ExecError::Cancelled), Some(CANCELLED))
    );
}

#[test]
fn no_file_may_be_made_before_the_agent_has_its_folder() {
    let talk = Talk::default();
    thread::scope(|scope| {
        let (told, is_told) = mpsc::channel();
        let waiting = &talk;
        scope.spawn(move || told.send(waiting.wait_for_folder()).unwrap());
        // Nothing else that has a place is taken for it.
        assert!(talk.hear(&credit(1)) && talk.hear(&frame(FrameType::Data, b"x")));
        assert!(is_told.recv_timeout(Duration::from_millis(50)).is_err());
        assert!(talk.hear(&frame(FrameType::Open, &[])));
        assert_eq!(is_told.recv(), Ok(Ok(())));
    });
    // A copy that is over makes none, even if the agent has the folder by now.
    assert!(talk.hear(&frame(FrameType::Cancel, &[])));
    assert_eq!(talk.wait_for_folder(), Err(Failure::Cancelled));
    for wrong in [frame(FrameType::Open, b"x"), frame(FrameType::Result, &[])] {
        let talk = Talk::default();
        assert!(!talk.hear(&wrong));
        assert_eq!(talk.wait_for_folder(), Err(Failure::Unheard));
    }
    let gone = Talk::default();
    gone.unheard();
    assert_eq!(gone.wait_for_folder(), Err(Failure::Unheard));
}

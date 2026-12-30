use super::*;
use crate::actions::Task;
use crate::machine::{Kind, load};
use crate::snapshots::{go_back, make_snapshot, snapshot_file};
use crate::testing::{Scratch, scratch_context};
use crate::vm_host::stand_in::RecordingHost;
use std::process::Command;

/// A stopped Windows machine on NVMe with a qcow2 disk of its own, and its disk and network card on
/// virtio if `moved`.
fn windows(context: &Context, scratch: &Scratch, moved: bool) -> Machine {
    let disk = scratch.path("windows.qcow2").display().to_string();
    let made = Command::new("qemu-img").args(["create", "-q", "-f", "qcow2", &disk, "1G"]).status().unwrap();
    assert!(made.success());
    let firmware = scratch.write("windows.fd", "firmware").display().to_string();
    let machine = Machine {
        kind: Kind::Windows,
        nvme: true,
        virtio_disk: moved,
        virtio_net: moved,
        ..Machine::new("windows", "Windows", &disk, &firmware)
    };
    machine.save_whole(context).unwrap();
    machine
}

/// Where the machine's file has the disk and the network card: on virtio or not.
fn saved_place(context: &Context, machine: &Machine) -> (bool, bool) {
    let saved = load(context, &machine.id).unwrap();
    assert!(saved.nvme, "a disk on NVMe or virtio stays off SATA");
    (saved.virtio_disk, saved.virtio_net)
}

/// What the disk's trial file holds, if there is one.
fn trial(context: &Context, machine: &Machine) -> Option<String> {
    let [trial, _] = virtio_disk_state_files(context, machine);
    fs::read_to_string(trial).ok()
}

/// A disk from after the move boots from virtio, and only from there.
#[test]
fn going_back_to_a_snapshot_from_after_the_move_keeps_the_disk_and_card_on_virtio() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "Automatic: before a start", true).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (true, true));
    assert_eq!(trial(&context, &machine), None, "it booted from virtio when the snapshot was taken");
}

/// A disk from before the move has no driver for virtio's disk or card.
#[test]
fn going_back_to_a_snapshot_from_before_the_move_puts_the_disk_and_card_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, false);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "before", false).unwrap();
    task.machine = Machine { virtio_disk: true, virtio_net: true, ..machine.clone() };
    task.machine.save_whole(&context).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (false, false));
    assert!(!task.machine.virtio_disk && !task.machine.virtio_net, "the task's copy goes back too");
}

/// An older app's note says nothing of virtio. A disk on virtio now stays there on a trial that a
/// Windows from before the move can fail without being kept off virtio; the card goes to Intel's.
#[test]
fn a_note_from_before_virtio_was_written_tries_the_disk_on_virtio_and_puts_the_card_back() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let tag = make_snapshot(&mut task, "older", false).unwrap();
    let note = snapshot_file(&context, &machine, &tag, ".json");
    fs::write(&note, r#"{"auto":false,"name":"older","nvme":true}"#).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert_eq!(saved_place(&context, &machine), (true, false));
    assert_eq!(trial(&context, &machine).as_deref(), Some("unsure"));
}

/// An older note that doesn't have the disk on NVMe, or a snapshot whose notes keep it off virtio,
/// says the disk was not on virtio then. Nor does an older note put a disk on virtio that isn't now.
#[test]
fn an_older_note_puts_the_disk_on_nvme_when_the_snapshot_says_it_was_not_on_virtio() {
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let [_, refused] = virtio_disk_state_files(&context, &machine);
    fs::write(&refused, "did not start\n").unwrap();
    let kept_off = make_snapshot(&mut task, "kept off virtio", false).unwrap();
    fs::remove_file(&refused).unwrap();
    let on_sata = make_snapshot(&mut task, "on SATA", false).unwrap();
    let older = r#"{"name":"x","nvme":true}"#;
    fs::write(snapshot_file(&context, &machine, &kept_off, ".json"), older).unwrap();
    fs::write(snapshot_file(&context, &machine, &on_sata, ".json"), r#"{"name":"y"}"#).unwrap();
    for tag in [&kept_off, &on_sata] {
        task.machine = machine.clone();
        task.machine.save_whole(&context).unwrap();
        go_back(&mut task, tag).unwrap();
        assert!(!load(&context, &machine.id).unwrap().virtio_disk, "{tag}");
        assert_eq!(trial(&context, &machine), None, "{tag}");
    }
    task.machine = Machine { virtio_disk: false, ..machine.clone() };
    task.machine.save_whole(&context).unwrap();
    fs::write(snapshot_file(&context, &machine, &on_sata, ".json"), older).unwrap();
    go_back(&mut task, &on_sata).unwrap();
    assert!(!load(&context, &machine.id).unwrap().virtio_disk && trial(&context, &machine).is_none());
}

#[test]
fn going_back_to_a_snapshot_restores_or_clears_the_sealed_agent_note() {
    use std::os::unix::fs::PermissionsExt;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, false);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let mark = crate::agent_link::mark_file(&context, &machine);

    let before_v2 = make_snapshot(&mut task, "before v2", false).unwrap();
    assert!(!snapshot_file(&context, &machine, &before_v2, ".state").join("agent-v2").exists());

    crate::agent_link::write_mark(&context, &machine).unwrap();
    let after_v2 = make_snapshot(&mut task, "after v2", false).unwrap();
    let kept = snapshot_file(&context, &machine, &after_v2, ".state").join("agent-v2");
    assert_eq!(fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);

    // Going back to a snapshot that has no `agent-v2` removes it.
    go_back(&mut task, &before_v2).unwrap();
    assert!(!mark.exists(), "snapshot from before v2 must clear the note");

    // Going back to a snapshot that has `agent-v2` puts it back empty and private.
    go_back(&mut task, &after_v2).unwrap();
    let meta = fs::symlink_metadata(&mark).unwrap();
    assert!(meta.is_file() && meta.len() == 0 && meta.permissions().mode() & 0o777 == 0o600);

    // Going back to an older snapshot without any `.state` folder also clears `agent-v2`.
    fs::remove_dir_all(snapshot_file(&context, &machine, &before_v2, ".state")).unwrap();
    go_back(&mut task, &before_v2).unwrap();
    assert!(!mark.exists(), "snapshot without .state folder must clear the note");
}

#[test]
fn going_back_clears_agent_v2_even_if_steps_after_disk_switch_or_a_later_note_fail() {
    use crate::agent_link::AgentMode;
    use crate::guest_end::GuestEnd;

    // 1. In `restore`, `agent-v2` is handled before later notes such as display state.
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, false);
    let display_note = display::state_file(&context, &machine);
    fs::write(&display_note, "{}").unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let before_v2 = make_snapshot(&mut task, "before v2", false).unwrap();
    let state = snapshot_file(&context, &machine, &before_v2, ".state");

    crate::agent_link::write_mark(&context, &machine).unwrap();
    fs::remove_file(&display_note).unwrap();
    fs::create_dir(&display_note).unwrap();
    assert!(restore(&context, &machine, &state).is_err(), "blocked display note must fail restore");
    let mark = crate::agent_link::mark_file(&context, &machine);
    assert!(!mark.exists(), "agent-v2 must be cleared before a failing later note");
    assert_ne!(GuestEnd::agent(&context, &machine, None).agent_mode(), AgentMode::SealedOnly);
    fs::remove_dir(&display_note).unwrap();

    // 2. In qcow2 `go_back`, `agent-v2` is cleared before the disk switch, so a failure right
    // after `change_snapshots` (e.g. `place_firmware`) cannot leave `agent-v2` standing.
    crate::agent_link::write_mark(&context, &machine).unwrap();
    fs::remove_file(&machine.vars).unwrap();
    fs::create_dir(&machine.vars).unwrap();
    assert!(go_back(&mut task, &before_v2).is_err(), "blocked firmware path must fail go_back");
    assert!(!mark.exists(), "agent-v2 must be cleared before the qcow2 disk switches");
    assert_ne!(GuestEnd::agent(&context, &machine, None).agent_mode(), AgentMode::SealedOnly);
    fs::remove_dir(&machine.vars).unwrap();
    fs::write(&machine.vars, "firmware").unwrap();

    // 3. When `go_back` is refused early (e.g. installing machine), `agent-v2` stays untouched.
    crate::agent_link::write_mark(&context, &machine).unwrap();
    task.machine.installing = true;
    assert!(go_back(&mut task, &before_v2).is_err());
    assert!(mark.is_file(), "early refusal must leave agent-v2 intact");
}

#[test]
fn failed_qcow2_disk_switch_puts_removed_agent_v2_notes_back() {
    use crate::agent_link::AgentMode;
    use crate::guest_end::GuestEnd;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let mut machine = windows(&context, &scratch, false);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());
    let before_v2 = make_snapshot(&mut task, "before v2", false).unwrap();

    // Mark the machine and also give it a throwaway clean state carrying `agent-v2`.
    crate::agent_link::write_mark(&context, &machine).unwrap();
    crate::throwaway::set_throwaway(&context, &mut machine, true).unwrap();
    let mark = crate::agent_link::mark_file(&context, &machine);
    let clean_mark = throwaway::clean_folder(&context, &machine).join(crate::agent_link::MARK_FILE);
    assert!(mark.is_file() && clean_mark.is_file());
    task.machine = machine.clone();

    // Hold the qcow2 disk open so `qemu-img snapshot -a` fails without changing the disk.
    let mut holder = Command::new("qemu-io")
        .args(["-f", "qcow2", &machine.disk])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = holder.stdin.take().unwrap();
    writeln!(input, "read 0 512").unwrap();
    let mut line = String::new();
    BufReader::new(holder.stdout.take().unwrap()).read_line(&mut line).unwrap();

    let result = go_back(&mut task, &before_v2);
    drop(input);
    let _ = holder.wait();

    assert!(result.is_err(), "locked qcow2 must fail go_back");
    for path in [&mark, &clean_mark] {
        let meta = fs::symlink_metadata(path).expect("agent-v2 must be put back after failed switch");
        assert!(meta.is_file() && meta.len() == 0 && meta.permissions().mode() & 0o777 == 0o600);
    }
    assert_eq!(GuestEnd::agent(&context, &machine, None).agent_mode(), AgentMode::SealedOnly);
}

#[test]
fn going_back_combines_restored_tokens_and_sealed_agent_note_end_to_end() {
    use crate::agent::TcpAgent;
    use crate::agent_link::AgentMode;
    use crate::guest_end::GuestEnd;
    use crate::network::GUEST_AGENT_PORT;
    use crate::testing::act_as_qemu;
    use crate::text::base64_decode;
    use guesthouse_agent_link_core::{GuestSession, MAX_SCRIPT_BYTES, WORD_RUN, WORD_SAID};
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::thread;

    const T1: &str = "11111111111111111111111111111111";
    const T2: &str = "22222222222222222222222222222222";
    const T3: &str = "33333333333333333333333333333333";

    let scratch = Scratch::new();
    let mut context = scratch_context(&scratch);
    context.agent = Arc::new(TcpAgent);
    let machine = windows(&context, &scratch, false);
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "start", machine.clone());

    // 1. Pre-v2 snapshot with T1, no `agent-v2`.
    fs::write(machine.token_file(&context), format!("{T1}\n")).unwrap();
    let pre_v2 = make_snapshot(&mut task, "pre v2", false).unwrap();

    // 2. Marked v2 snapshot with T1 and a waiting T2.
    crate::agent_link::write_mark(&context, &machine).unwrap();
    fs::write(crate::token_change::next_token_file(&context, &machine), format!("{T2}\n")).unwrap();
    let marked_waiting = make_snapshot(&mut task, "marked waiting", false).unwrap();

    // Machine moves on to T3 and drops `agent-v2`.
    fs::write(machine.token_file(&context), format!("{T3}\n")).unwrap();
    let _ = fs::remove_file(crate::token_change::next_token_file(&context, &machine));
    crate::agent_link::remove_mark(&context, &machine);

    // Go back to `marked_waiting`: `agent-v2` returns, T1 is restored, T2 waits with `.again`.
    go_back(&mut task, &marked_waiting).unwrap();
    assert!(crate::agent_link::mark_file(&context, &machine).is_file());
    assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap().trim(), T1);
    assert_eq!(
        fs::read_to_string(crate::token_change::next_token_file(&context, &machine)).unwrap().trim(),
        T2
    );
    assert!(machine.folder(&context).join(crate::token_change::AGAIN_FILE).is_file());
    assert_eq!(GuestEnd::agent(&context, &machine, None).agent_mode(), AgentMode::SealedOnly);

    // Stand-in guest already holds T2 and speaks `gh-agent-2`, handling token rotation.
    let guest_token = Arc::new(Mutex::new(T2.to_owned()));
    let guest_tok_c = Arc::clone(&guest_token);
    let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
    let wire_c = Arc::clone(&wire);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let mut n = 0usize;
        while let Ok((mut stream, _)) = listener.accept() {
            n += 1;
            let tok = guest_tok_c.lock().unwrap().clone();
            let mut hello = Vec::new();
            let mut b = [0u8; 1];
            while let Ok(1) = stream.read(&mut b) {
                hello.push(b[0]);
                if b[0] == b'\n' {
                    break;
                }
            }
            wire_c.lock().unwrap().extend_from_slice(&hello);
            let g = format!("{n:032x}");
            let (line2, session) = GuestSession::start(tok.as_bytes(), &hello, &g).unwrap();
            let _ = stream.write_all(line2.as_bytes());
            let (opener, sealer) = session.into_parts();
            let Ok(frame) = opener.open_from(&mut stream, &[WORD_RUN], MAX_SCRIPT_BYTES) else {
                continue;
            };
            let script = String::from_utf8(frame.body).unwrap();
            let reply = if let Some(new) = crate::token_change::token_in_change(&script) {
                *guest_tok_c.lock().unwrap() = new.to_owned();
                "token changed\r\n"
            } else {
                "up\r\n"
            };
            let _ = sealer.seal_to(&mut stream, WORD_SAID, reply.as_bytes());
        }
    });
    let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, port)]);

    // `ask_guest` recovers T2 over v2, keeps `.again`'s follow-up waiting, and `finish_token_change`
    // rotates T2 to a fresh token over v2.
    assert_eq!(context.ask_guest(&machine, "'up'", 5, None), "up\r\n");
    assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap().trim(), T2);
    let end = GuestEnd::agent(&context, &machine, None);
    assert_eq!(end.agent_mode(), AgentMode::SealedOnly);
    crate::token_change::finish_token_change(&context, &machine, &end);
    let final_tok = fs::read_to_string(machine.token_file(&context)).unwrap().trim().to_owned();
    assert!(final_tok != T1 && final_tok != T2 && final_tok != T3, "{final_tok}");
    assert_eq!(*guest_token.lock().unwrap(), final_tok);
    assert!(!crate::token_change::next_token_file(&context, &machine).exists());
    assert!(!machine.folder(&context).join(crate::token_change::AGAIN_FILE).exists());
    let seen = wire.lock().unwrap();
    for tok in [T1, T2, T3, final_tok.as_str()] {
        assert!(!seen.windows(8).any(|w| tok.as_bytes().windows(8).any(|t| t == w)));
    }
    drop(_qemu);

    // 3. Now go back to `pre_v2`: `agent-v2` is removed and T1 returns with a fresh waiting token.
    go_back(&mut task, &pre_v2).unwrap();
    assert!(!crate::agent_link::mark_file(&context, &machine).exists());
    assert_eq!(fs::read_to_string(machine.token_file(&context)).unwrap().trim(), T1);
    assert!(crate::token_change::next_token_file(&context, &machine).is_file());
    assert_ne!(GuestEnd::agent(&context, &machine, None).agent_mode(), AgentMode::SealedOnly);

    // A legacy agent holding T1 answers and rotates to the fresh token.
    let legacy_tok = Arc::new(Mutex::new(T1.to_owned()));
    let legacy_c = Arc::clone(&legacy_tok);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        while let Ok((mut stream, _)) = listener.accept() {
            let mut line = Vec::new();
            let mut b = [0u8; 1];
            while let Ok(1) = stream.read(&mut b) {
                line.push(b[0]);
                if b[0] == b'\n' {
                    break;
                }
            }
            if line.starts_with(b"gh-agent-2 ") {
                continue;
            }
            let text = String::from_utf8_lossy(&line);
            if let Some((tok, b64)) = text.trim().split_once(' ')
                && tok == *legacy_c.lock().unwrap()
                && let Some(decoded) = base64_decode(b64)
            {
                let script = String::from_utf8_lossy(&decoded);
                let reply = if let Some(new) = crate::token_change::token_in_change(&script) {
                    *legacy_c.lock().unwrap() = new.to_owned();
                    "token changed\r\n"
                } else {
                    "up\r\n"
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        }
    });
    let _qemu = act_as_qemu(&context, &machine, None, &[(GUEST_AGENT_PORT, port)]);
    assert_eq!(context.ask_guest(&machine, "'up'", 5, None), "up\r\n");
    let end = GuestEnd::agent(&context, &machine, None);
    crate::token_change::finish_token_change(&context, &machine, &end);
    let rotated = fs::read_to_string(machine.token_file(&context)).unwrap().trim().to_owned();
    assert_ne!(rotated, T1);
    assert_eq!(*legacy_tok.lock().unwrap(), rotated);
}

/// The disk would be the snapshot's by the time the note is missed.
#[test]
fn going_back_is_refused_before_anything_changes_if_a_note_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = windows(&context, &scratch, true);
    let notes = [gpu_identity::state_file(&context, &machine), display::state_file(&context, &machine)];
    notes.iter().for_each(|note| fs::write(note, "{}").unwrap());
    crate::agent_link::write_mark(&context, &machine).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "go_back", machine.clone());
    let tag = make_snapshot(&mut task, "Mine", false).unwrap();
    let state = snapshot_file(&context, &machine, &tag, ".state");
    let write = |byte: u8| {
        let words = ["-f", "qcow2", "-c", &format!("write -P {byte} 0 64k"), &machine.disk];
        assert!(Command::new("qemu-io").args(words).output().unwrap().status.success());
    };
    let is_still = |byte: u8| {
        let words = ["-f", "qcow2", "-r", "-c", &format!("read -P {byte} 0 64k"), &machine.disk];
        Command::new("qemu-io").args(words).output().unwrap().status.success()
    };
    write(0x22);
    let kept = state.join(name_of(&notes[0]));
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o000)).unwrap();
    let refused = go_back(&mut task, &tag).unwrap_err().0;
    assert!(refused.contains("can't be read") && is_still(0x22), "{refused}");
    fs::set_permissions(&kept, fs::Permissions::from_mode(0o600)).unwrap();
    // A folder or a link by the name of a note is none, and doesn't say that there was none either.
    let mark = state.join(MARK_FILE);
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("is not a file") && is_still(0x22));
    fs::remove_dir(&mark).unwrap();
    std::os::unix::fs::symlink("nowhere", &mark).unwrap();
    assert!(go_back(&mut task, &tag).unwrap_err().0.contains("is not a file") && is_still(0x22));
    fs::remove_file(&mark).unwrap();
    crate::agent_link::write_mark_in(&state).unwrap();
    go_back(&mut task, &tag).unwrap();
    assert!(!is_still(0x22) && crate::agent_link::mark_file(&context, &machine).is_file());
}

/// It would lack them later, and going back would take them for notes there were none of.
#[test]
fn no_snapshot_is_taken_of_a_throwaway_whose_clean_notes_cannot_be_read() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    let context = scratch_context(&scratch);
    let machine = Machine { throwaway: true, ..windows(&context, &scratch, true) };
    machine.save_whole(&context).unwrap();
    crate::agent_link::write_mark(&context, &machine).unwrap();
    throwaway::keep_notes(&machine.folder(&context)).unwrap();
    let clean = throwaway::clean_folder(&context, &machine);
    fs::set_permissions(&clean, fs::Permissions::from_mode(0o000)).unwrap();
    let host = RecordingHost::default();
    let mut task = Task::new(&context, &host, "take_snapshot", machine.clone());
    let refused = make_snapshot(&mut task, "Mine", false);
    fs::set_permissions(&clean, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(refused.unwrap_err().0.contains("can't be read"));
    let tag = make_snapshot(&mut task, "Mine", false).unwrap();
    assert!(snapshot_file(&context, &machine, &tag, ".state").join(MARK_FILE).is_file());
}

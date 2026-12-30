//! `mcp-agent`'s copies: which folders they may use, that they never leave them, and how big and how
//! long they may be.

use super::mcp_agent_tests::{Guest, Peer, ask, code, machine, result};
use super::*;
use crate::machine::{McpFolder, McpFolderMode};
use guesthouse_guest_exec::{FrameType, OpenKind};
use rustix::fs::{CWD, FileType, Mode, mknodat};
use serde_json::{Value, json};
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MIB: usize = 1024 * 1024;

/// A machine that allows one folder, called `files`, and at most 1 MiB for a copy.
struct Pc {
    context: Context,
    folder: PathBuf,
    outside: PathBuf,
    _scratch: Scratch,
}

fn pc(mode: McpFolderMode) -> Pc {
    pc_with_hidden(mode, false)
}

fn pc_with_hidden(mode: McpFolderMode, hidden: bool) -> Pc {
    let scratch = Scratch::new();
    let (folder, outside) = (scratch.path("home/files"), scratch.path("home/outside"));
    fs::create_dir_all(folder.join("sub")).unwrap();
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::write(folder.join("a.txt"), "inside").unwrap();
    fs::write(folder.join("sub/b.txt"), "deeper").unwrap();
    fs::write(outside.join("secret"), "secret").unwrap();
    let context = machine(&scratch, |machine| {
        let path = folder.display().to_string();
        machine.mcp_folders = vec![McpFolder { name: "files".into(), path, mode, hidden }];
        machine.mcp_cp_max_mib = Some(1);
    });
    Pc { context, folder, outside, _scratch: scratch }
}

fn copy(op: &str, host_path: &str) -> Value {
    json!({"op": op, "folder": "files", "host_path": host_path, "guest_path": "/guest/file"})
}

impl Pc {
    /// The names in the folder, hidden ones too.
    fn names(&self) -> Vec<String> {
        crate::machine::sorted_names(&self.folder)
    }

    fn refusal(&self, op: &str, host_path: &str) -> String {
        code(&ask(&self.context, &copy(op, host_path), &Guest::never())).to_owned()
    }
}

/// Everything of a file that comes in, up to its end.
fn received(peer: &mut Peer) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    loop {
        let frame = peer.next()?;
        match frame.kind {
            FrameType::Data if frame.payload.is_empty() => return Some(bytes),
            FrameType::Data => bytes.extend(frame.payload),
            _ => return None,
        }
    }
}

/// A guest that takes a file and hands on where it went and what was in it.
fn taker() -> (Guest, mpsc::Receiver<(String, Vec<u8>)>) {
    let (sender, taken) = mpsc::channel();
    let guest = Guest::new(move |peer, open| {
        let OpenKind::CpPut(put) = open else { panic!("{open:?}") };
        let bytes = received(peer).unwrap();
        peer.copied(bytes.len() as u64);
        sender.send((put.path, bytes)).unwrap();
    });
    (guest, taken)
}

/// A guest that has a file of so many bytes.
fn giver(length: usize) -> Guest {
    Guest::new(move |peer, open| {
        assert!(matches!(open, OpenKind::CpGet(_)), "{open:?}");
        for piece in vec![b'g'; length].chunks(60_000) {
            if !peer.send(FrameType::Data, piece) {
                return;
            }
        }
        if peer.send(FrameType::Data, b"") {
            peer.copied(length as u64);
        }
    })
}

#[test]
fn a_folder_allows_the_way_its_mode_says_and_no_other() {
    use McpFolderMode::{Read, ReadWrite, Write};
    for (mode, may_read, may_write) in [(Read, true, false), (Write, false, true), (ReadWrite, true, true)] {
        let pc = pc(mode);
        if may_read {
            let (guest, taken) = taker();
            let answer = ask(&pc.context, &copy("cp_in", "sub/b.txt"), &guest);
            assert_eq!(result(&answer), &json!({"bytes": 6, "error": null, "files": 1}));
            assert_eq!(taken.recv().unwrap(), ("/guest/file".to_owned(), b"deeper".to_vec()));
        } else {
            assert_eq!(pc.refusal("cp_in", "a.txt"), "permission_denied");
        }
        if may_write {
            for (path, length) in [("new", 0), ("sub/new", 7), ("a.txt", MIB)] {
                let answer = ask(&pc.context, &copy("cp_out", path), &giver(length));
                assert_eq!(result(&answer), &json!({"bytes": length, "error": null, "files": 1}));
                assert_eq!(fs::read(pc.folder.join(path)).unwrap(), vec![b'g'; length]);
            }
            assert_eq!(pc.names(), ["a.txt", "new", "sub"]);
        } else {
            assert_eq!(pc.refusal("cp_out", "new"), "permission_denied");
            assert_eq!(pc.names(), ["a.txt", "sub"]);
        }
    }
}

#[test]
fn a_copy_needs_no_permission_to_run_commands_but_a_folder_that_was_allowed() {
    let pc = pc(McpFolderMode::ReadWrite);
    assert!(!crate::machine::load(&pc.context, "work").unwrap().allow_mcp_exec);
    let mut request = copy("cp_in", "a.txt");
    request["folder"] = "other".into();
    assert_eq!(code(&ask(&pc.context, &request, &Guest::never())), "permission_denied");
}

#[test]
fn a_guest_folder_takes_the_files_own_name() {
    let pc = pc(McpFolderMode::Read);
    let (guest, taken) = taker();
    let mut request = copy("cp_in", "sub/b.txt");
    request["guest_path"] = "/guest/".into();
    ask(&pc.context, &request, &guest);
    assert_eq!(taken.recv().unwrap().0, "/guest/b.txt");
}

#[test]
fn a_path_that_leads_out_of_the_folder_is_never_followed() {
    let pc = pc(McpFolderMode::ReadWrite);
    symlink(pc.outside.join("secret"), pc.folder.join("link")).unwrap();
    symlink("a.txt", pc.folder.join("near")).unwrap();
    symlink("nowhere", pc.folder.join("dangling")).unwrap();
    symlink(&pc.outside, pc.folder.join("way")).unwrap();
    symlink("sub", pc.folder.join("short")).unwrap();
    let absolute = pc.folder.join("a.txt").display().to_string();
    for path in [
        "link",
        "near",
        "dangling",
        "way/secret",
        "way/new",
        "way/sub/new",
        "short/b.txt",
        "../outside/secret",
        "..",
        "sub/../a.txt",
        "sub/..",
        "..\\outside",
        "/etc/passwd",
        &absolute,
        "C:secret",
        "c:\\secret",
    ] {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(pc.refusal(op, path), "permission_denied", "{op} {path}");
        }
    }
    assert_eq!(fs::read(pc.outside.join("secret")).unwrap(), b"secret");
    assert_eq!(fs::read_dir(pc.outside.join("sub")).unwrap().count(), 0);
}

#[test]
fn a_path_that_is_no_path_or_names_no_file_is_said_to_be() {
    let pc = pc(McpFolderMode::ReadWrite);
    mknodat(CWD, pc.folder.join("pipe"), FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let socket = std::os::unix::net::UnixListener::bind(pc.folder.join("sock")).unwrap();
    let long = "a/".repeat(2048) + "b";
    let long_name = "a".repeat(300);
    for path in
        ["", ".", "./a.txt", "sub//b.txt", "sub/", "a\\b", "a\0b", &long, &long_name, "sub", "pipe", "sock"]
    {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(pc.refusal(op, path), "invalid_argument", "{op} {path:?}");
        }
    }
    drop(socket);
    assert_eq!(pc.refusal("cp_in", "none"), "not_found");
    for path in ["none/new", "a.txt/new"] {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(pc.refusal(op, path), "not_found", "{op} {path}");
        }
    }
    assert!(!pc.folder.join("none").exists(), "no folder is made for a copy");
    for (field, value) in [
        ("guest_path", json!("")),
        ("guest_path", json!("a\0")),
        ("guest_path", json!("a".repeat(4097))),
        ("guest_path", Value::Null),
        ("host_path", json!(1)),
        ("folder", Value::Null),
        ("timeout_ms", json!(0)),
        ("timeout_ms", json!(600_001)),
        ("admin", json!(true)),
    ] {
        let mut request = copy("cp_in", "a.txt");
        request[field] = value;
        assert_eq!(code(&ask(&pc.context, &request, &Guest::never())), "invalid_argument", "{request}");
    }
}

/// The folder was a good one when it was added, and is looked at again for every copy.
#[test]
fn a_folder_that_became_something_else_is_refused() {
    let change = |pc: &Pc, path: PathBuf| {
        let mut machine = crate::machine::load(&pc.context, "work").unwrap();
        machine.mcp_folders[0].path = path.display().to_string();
        machine.save(&pc.context).unwrap();
    };
    let both = |pc: &Pc, expected: &str| {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(pc.refusal(op, "secret"), expected, "{op}");
        }
    };
    let pc = pc(McpFolderMode::ReadWrite);
    fs::rename(&pc.folder, pc.folder.with_extension("old")).unwrap();
    both(&pc, "not_found");
    symlink(&pc.outside, &pc.folder).unwrap();
    both(&pc, "permission_denied");
    fs::remove_file(&pc.folder).unwrap();
    fs::write(&pc.folder, "a file").unwrap();
    both(&pc, "permission_denied");

    let machines = pc.context.paths.machines.clone();
    for path in
        [machines.clone(), machines.join("work"), pc.context.paths.home.clone(), "/".into(), "a".into()]
    {
        change(&pc, path);
        both(&pc, "permission_denied");
    }
    // A machine whose disk is in the folder came later.
    change(&pc, pc.outside.clone());
    let disk = pc.outside.join("sub/disk.qcow2");
    fs::write(&disk, "").unwrap();
    let other = Machine { kind: Kind::Plain, ..Machine::new("other", "Other", disk.to_str().unwrap(), "/v") };
    fs::create_dir_all(other.folder(&pc.context)).unwrap();
    other.save(&pc.context).unwrap();
    both(&pc, "permission_denied");
}

#[test]
fn a_file_larger_than_the_limit_never_reaches_the_guest() {
    let pc = pc(McpFolderMode::Read);
    let file = fs::File::create(pc.folder.join("big")).unwrap();
    file.set_len(MIB as u64 + 1).unwrap();
    let guest = Guest::never();
    let answer = ask(&pc.context, &copy("cp_in", "big"), &guest);
    assert_eq!(code(&answer), "size_limit_exceeded");
    assert_eq!(answer["message"], "The file is larger than the copy limit of 1 MiB.");
    assert_eq!(guest.connections.load(Ordering::Acquire), 0);
    file.set_len(MIB as u64).unwrap();
    let (guest, taken) = taker();
    assert_eq!(result(&ask(&pc.context, &copy("cp_in", "big"), &guest))["bytes"], MIB);
    assert_eq!(taken.recv().unwrap().1.len(), MIB);
}

#[test]
fn a_guests_file_larger_than_the_limit_is_cut_off_and_leaves_what_was_there() {
    let pc = pc(McpFolderMode::Write);
    let (told, stopped) = mpsc::channel();
    let guest = Guest::new(move |peer, _| {
        // A guest that never stops by itself, whatever it is told.
        while peer.send(FrameType::Data, &[b'g'; 60_000]) {}
        told.send(()).unwrap();
    });
    let answer = ask(&pc.context, &copy("cp_out", "a.txt"), &guest);
    assert_eq!(code(&answer), "size_limit_exceeded");
    let message = answer["message"].as_str().unwrap();
    assert!(message.starts_with("The file is larger than the copy limit of 1 MiB."), "{message}");
    stopped.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(pc.names(), ["a.txt", "sub"], "no temporary file is left either");
    assert_eq!(fs::read(pc.folder.join("a.txt")).unwrap(), b"inside");
    let answer = ask(&pc.context, &copy("cp_out", "new"), &giver(MIB + 1));
    assert_eq!(code(&answer), "size_limit_exceeded", "one byte is enough");
    assert_eq!(pc.names(), ["a.txt", "sub"]);
}

#[test]
fn a_copy_whose_time_is_up_is_cancelled_and_says_what_may_be_left() {
    let pc = pc(McpFolderMode::ReadWrite);
    for op in ["cp_in", "cp_out"] {
        let (told, cancelled) = mpsc::channel();
        let guest = Guest::new(move |peer, _| {
            peer.send(FrameType::Credit, &1u32.to_le_bytes());
            told.send(peer.wait_for_cancel()).unwrap();
        });
        let mut request = copy(op, "a.txt");
        request["timeout_ms"] = 100.into();
        let at = Instant::now();
        let answer = ask(&pc.context, &request, &guest);
        assert!(at.elapsed() < Duration::from_secs(3), "{:?}", at.elapsed());
        assert!(cancelled.recv().unwrap());
        let result = result(&answer);
        assert_eq!((&result["error"], &result["bytes"]), (&json!("timeout"), &json!(0)));
        let message = result["message"].as_str().unwrap();
        assert!(message.starts_with("The time was up. ") && !message.contains("cancelled"), "{message}");
        assert_eq!(message.contains(".gh-cp-*"), op == "cp_in", "{message}");
        assert_eq!(pc.names(), ["a.txt", "sub"]);
        assert_eq!(fs::read(pc.folder.join("a.txt")).unwrap(), b"inside");
    }
}

#[test]
fn a_copy_that_the_other_end_gave_up_is_cancelled_and_not_out_of_time() {
    let pc = pc(McpFolderMode::ReadWrite);
    for op in ["cp_in", "cp_out"] {
        let guest = Guest::new(|peer, _| assert!(peer.wait_for_cancel()));
        let (answer, took) = super::mcp_agent_tests::stopped(&pc.context, &copy(op, "a.txt"), &guest, false);
        assert_eq!(result(&answer)["error"], "cancelled", "{answer}");
        assert!(took < Duration::from_secs(2), "{took:?}");
    }
    assert_eq!(pc.names(), ["a.txt", "sub"]);
}

#[test]
fn hidden_names_are_refused_unless_the_folder_allows_them() {
    let pc = pc(McpFolderMode::ReadWrite);
    fs::create_dir_all(pc.folder.join(".git")).unwrap();
    fs::create_dir_all(pc.folder.join("sub/.hidden")).unwrap();
    fs::write(pc.folder.join(".env"), "SECRET=1").unwrap();
    fs::write(pc.folder.join(".git/config"), "[core]\n").unwrap();
    fs::write(pc.folder.join("sub/.secret"), "x").unwrap();
    fs::write(pc.folder.join("sub/.hidden/file"), "y").unwrap();
    fs::write(pc.folder.join("..dots"), "z").unwrap();
    for path in
        [".env", ".git/config", "sub/.secret", "sub/.hidden/file", "sub/.hidden/new", "..dots", ".none"]
    {
        for op in ["cp_in", "cp_out"] {
            let answer = ask(&pc.context, &copy(op, path), &Guest::never());
            assert_eq!(code(&answer), "permission_denied", "{op} {path}");
            let message = answer["message"].as_str().unwrap();
            assert!(!message.contains("files") && !message.contains('/'), "{op} {path}: {message}");
        }
    }
    assert_eq!(fs::read(pc.folder.join(".git/config")).unwrap(), b"[core]\n");

    let allowed = pc_with_hidden(McpFolderMode::ReadWrite, true);
    fs::create_dir_all(allowed.folder.join(".git")).unwrap();
    fs::write(allowed.folder.join(".env"), "SECRET=1").unwrap();
    fs::write(allowed.folder.join(".git/config"), "[core]\n").unwrap();
    symlink(allowed.outside.join("secret"), allowed.folder.join(".link")).unwrap();
    let (guest, taken) = taker();
    let answer = ask(&allowed.context, &copy("cp_in", ".env"), &guest);
    assert_eq!(result(&answer), &json!({"bytes": 8, "error": null, "files": 1}));
    assert_eq!(taken.recv().unwrap(), ("/guest/file".to_owned(), b"SECRET=1".to_vec()));
    let answer = ask(&allowed.context, &copy("cp_out", ".git/config"), &giver(4));
    assert_eq!(result(&answer), &json!({"bytes": 4, "error": null, "files": 1}));
    assert_eq!(fs::read(allowed.folder.join(".git/config")).unwrap(), b"gggg");
    // Links, traversal and dot parts remain refused even when hidden names are allowed.
    for (path, expected) in [
        (".link", "permission_denied"),
        ("../outside/secret", "permission_denied"),
        ("./.env", "invalid_argument"),
    ] {
        for op in ["cp_in", "cp_out"] {
            assert_eq!(allowed.refusal(op, path), expected, "{op} {path}");
        }
    }
}

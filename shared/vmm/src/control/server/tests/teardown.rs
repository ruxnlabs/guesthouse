// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! A stuck control operation can keep guest memory alive even after the disks are safe.

use super::*;
use crate::storage::last_saves::{EXIT_NOT_SAVED, EXIT_TEARDOWN, LastSaves};
use std::process::Command;

const CHILD: &str = "GUESTHOUSE_VMM_TEST_TEARDOWN";

#[test]
fn the_end_is_bounded_even_when_a_control_request_or_a_device_never_returns() {
    for kind in ["control", "device", "failed", "unwritable", "locked", "slow"] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let mut command = Command::new(std::env::current_exe().unwrap());
        if kind == "unwritable" {
            command.stderr(std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap());
        }
        let child = command
            .args(["--exact", "control::server::tests::teardown::stuck_child", "--nocapture"])
            .current_dir(dir.path())
            .env(CHILD, kind)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&child.stderr);
        if kind == "failed" {
            assert_eq!(child.status.code(), Some(EXIT_NOT_SAVED), "{said}");
            assert!(said.contains("gave up on disk 1"), "{said}");
        } else {
            assert_eq!(child.status.code(), Some(EXIT_TEARDOWN), "{kind}: {said}");
            if matches!(kind, "control" | "device" | "slow") {
                assert!(said.contains("saved") && said.contains("shutting down"), "{said}");
            }
            assert!(!said.contains("may be missing"), "{said}");
        }
    }
}

#[test]
fn stuck_child() {
    let Some(kind) = std::env::var_os(CHILD) else { return };
    let saved = kind != "failed";
    let saves = LastSaves::within(
        vec![("disk 1".into(), Box::new(move || saved))],
        Duration::ZERO,
        Duration::from_millis(500),
    );
    let _teardown = saves.through_teardown();
    saves.start_watch().unwrap();
    let stuck = Duration::from_secs(3);
    if kind == "device" || kind == "unwritable" || kind == "locked" || kind == "slow" {
        let held = (kind == "locked" || kind == "slow").then(|| io::stderr().lock());
        saves.vcpus_have_ended();
        saves.wait();
        if kind == "slow" {
            thread::sleep(Duration::from_millis(850));
            drop(held);
        }
        thread::sleep(stuck);
        std::process::exit(42);
    } else {
        let sock = std::env::current_dir().unwrap().join("vmm.sock");
        let (tx, rx) = mpsc::sync_channel(1);
        let mut target = FakeTarget::new();
        target.eject_delay = stuck;
        target.eject_entered = Mutex::new(Some(tx));
        let mut server = ControlServer::bind(sock.clone()).unwrap().start(Arc::new(target)).unwrap();
        let mut client = UnixStream::connect(&sock).unwrap();
        writeln!(client, "{}", json!({"op":"disc_eject"})).unwrap();
        rx.recv_timeout(stuck).unwrap();
        saves.vcpus_have_ended();
        server.shutdown();
    }
}

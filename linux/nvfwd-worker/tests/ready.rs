// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! What the program tells whoever starts it.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// What came over the socket it was given as standard input, and on standard error once it was ended.
fn start(folder: &Path, allow: &Path) -> (Vec<u8>, String) {
    let (mut ready, theirs) = UnixStream::pair().unwrap();
    ready.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_guesthouse-nvfwd-worker"));
    command.arg("--sock").arg(folder.join("sock")).arg("--log").arg(folder.join("log"));
    command.arg("--allow").arg(allow).args(["--nogpu", "1", "--require-sandbox", "0"]);
    command.env("GUESTHOUSE_READY_ON_STDIN", "1").stderr(Stdio::piped()).stdin(OwnedFd::from(theirs));
    let mut child = command.spawn().unwrap();
    drop(command);
    let mut said = Vec::new();
    ready.read_to_end(&mut said).unwrap();
    child.kill().unwrap();
    let output = child.wait_with_output().unwrap();
    (said, String::from_utf8_lossy(&output.stderr).into_owned())
}

#[test]
fn it_says_so_once_when_it_is_ready_and_why_when_it_never_is() {
    let folder = tempfile::tempdir().unwrap();
    let allow = folder.path().join("allow");
    std::fs::write(&allow, "ioctl 0x29\n").unwrap();
    let (said, errors) = start(folder.path(), &allow);
    assert_eq!(said, b"\n", "{errors}");
    let other = folder.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let (said, errors) = start(&other, &folder.path().join("missing"));
    assert!(said.is_empty());
    assert!(errors.contains("missing: No such file"), "{errors}");
}

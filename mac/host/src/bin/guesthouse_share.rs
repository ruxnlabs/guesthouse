// SPDX-License-Identifier: GPL-2.0-or-later
//! `guesthouse-share`: QEMU starts this for each connection a Windows guest makes to its shared
//! folder over `guestfwd`, with the connection on stdin and stdout and configuration in `SHARE`,
//! `SHARE_KEY`, and `SHARE_ACCESS`.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    guesthouse_share_core::run_stdio()
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-share runs on macOS only.");
    std::process::ExitCode::FAILURE
}

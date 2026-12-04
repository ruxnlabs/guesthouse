// SPDX-License-Identifier: GPL-2.0-or-later
//! `guesthouse-vm`: headless CLI entrypoint (no-op on non-macOS so the workspace builds everywhere).

#[cfg(target_os = "macos")]
#[path = "guesthouse_vm/real.rs"]
mod real;

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    real::main()
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    std::process::ExitCode::SUCCESS
}

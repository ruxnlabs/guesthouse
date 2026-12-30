// SPDX-License-Identifier: LicenseRef-RUXN-Personal-1.1
//! The worker serves one VMM connection and exits when it closes.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    guesthouse_virgl_worker::main_linux()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("guesthouse-virgl-worker is only supported on Linux");
    std::process::ExitCode::from(2)
}

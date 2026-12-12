//! Guesthouse's window in a Windows guest, `guesthouse-guest-app.exe`: how this guest stands with its
//! host, for the person signed in to it. It runs as that user, with an icon in the notification area
//! whose menu opens the window, opens the shared folder and copies diagnostics.
//!
//! The window shows whether the agent's service runs, whether the VM's serial controller is there,
//! whether this session's helpers run, Guesthouse Tools' version, the display adapters and screens,
//! the shared folder, and the service's logs. It reads them every few seconds on a thread of its own
//! ([`facts`] says what they are, `windows/gather.rs` reads them). The one change it offers,
//! restarting the agent's service, asks Windows' consent first.
//!
//! `--tray` starts it in the notification area only, as at sign-in; with no argument the window opens
//! too. One runs in each session: starting another brings the first one's window up.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod diagnostics;
#[cfg(any(windows, test))]
mod facts;
#[cfg(any(windows, test))]
mod parse;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
fn main() {
    eprintln!(
        "guesthouse-guest-app is Guesthouse's window inside a Windows guest, and runs only there. It is built elsewhere only for its tests."
    );
    std::process::exit(1);
}

#[cfg(windows)]
fn main() {
    let tray_only = std::env::args().skip(1).any(|arg| arg.eq_ignore_ascii_case("--tray"));
    std::process::exit(windows::run(tray_only));
}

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
mod notices;
#[cfg(any(windows, test))]
mod parse;
#[cfg(any(windows, test))]
mod programs;
#[cfg(any(windows, test))]
mod readiness;
#[cfg(any(windows, test))]
mod report;
#[cfg(any(windows, test))]
mod timeline;
#[cfg(any(windows, test))]
mod verdict;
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
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    // `--soak N`, for testing only: N rounds of the tray's work, with the process's handles, GDI and
    // USER objects and private bytes before and after, to show nothing leaks.
    if let Some(at) = arguments.iter().position(|arg| arg.eq_ignore_ascii_case("--soak")) {
        let rounds = arguments.get(at + 1).and_then(|n| n.parse().ok()).unwrap_or(100);
        let only = arguments.get(at + 2).cloned();
        std::process::exit(windows::soak(rounds, only.as_deref()));
    }
    // `--window [--at N]`: the window's own process, which the tray's starts.
    if arguments.iter().any(|arg| arg.eq_ignore_ascii_case("--window")) {
        let at = arguments
            .iter()
            .position(|arg| arg.eq_ignore_ascii_case("--at"))
            .and_then(|at| arguments.get(at + 1));
        std::process::exit(windows::run_window(at.map(String::as_str)));
    }
    let tray_only = arguments.iter().any(|arg| arg.eq_ignore_ascii_case("--tray"));
    std::process::exit(windows::run(tray_only));
}

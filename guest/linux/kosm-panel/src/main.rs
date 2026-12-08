//! guesthouse-kosm-panel: Kosmodrom's settings in this guest, in a window, in the app menu as
//! Kosmodrom. It shows whether Kosmodrom is up, the graphics device, the driver package, the x86-64
//! driver, FEX and FEX's rule, and changes only what exists: `/etc/guesthouse/graphics.conf` and
//! FEX's system-wide rule through `kosm-panel-helper` under `pkexec` (the window itself never runs
//! as root), a program's FEX AppConfig for FEX's Vulkan thunk in the account's own `~/.fex-emu`,
//! and `guesthouse-steam-quiet` under Plasma.
//!
//! The window is drawn with GPUI in the shared window's pieces (`guesthouse-ui`), which needs a
//! display and a Vulkan device. Where there is none it prints the status and says why on stderr.

// The window is a Linux guest's. Elsewhere what reads and writes the settings still builds, for its tests.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

#[cfg(unix)]
mod conf;
#[cfg(unix)]
mod fex;
#[cfg(target_os = "linux")]
mod field;
#[cfg(unix)]
mod guest;
#[cfg(target_os = "linux")]
mod pages;
#[cfg(unix)]
mod root;
#[cfg(unix)]
mod steam;
#[cfg(target_os = "linux")]
mod view;
#[cfg(target_os = "linux")]
mod window;

use std::process::ExitCode;

const PROGRAM: &str = "guesthouse-kosm-panel";

#[cfg(unix)]
fn main() -> ExitCode {
    let seen = guest::look();
    let why = match open(&seen) {
        Ok(()) => return ExitCode::SUCCESS,
        Err(why) => why,
    };
    // No window here: the status page as text.
    for fact in seen.status(seen.conf().default.route) {
        println!("{}", fact.line());
    }
    eprintln!("{PROGRAM}: the window can't open here: {why}");
    ExitCode::FAILURE
}

/// The window, until it closes. `Err` says why there is none.
#[cfg(target_os = "linux")]
fn open(seen: &guest::Seen) -> Result<(), String> {
    // Before anything of GPUI's: it panics where no window can open.
    guesthouse_ui::check_window().map_err(|why| why.to_string())?;
    window::run(seen.clone())
}

#[cfg(all(unix, not(target_os = "linux")))]
fn open(_seen: &guest::Seen) -> Result<(), String> {
    Err("it is a Linux guest's".to_owned())
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("{PROGRAM} is for a Linux guest");
    ExitCode::FAILURE
}

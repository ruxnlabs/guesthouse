//! The AppImage's install window. It runs from inside the AppImage before anything is installed: it
//! shows what install.sh would do on this PC, installs on Install, and starts the installed app. The app
//! never runs from the AppImage itself, as the AppImage's folder goes away when it stops and a VM must
//! outlive it. Its pages are the Windows installer's, from `guesthouse_ui::setup`; what it does is
//! app-core's `payload_install`.
//!
//! Where no window can open (no display, no Vulkan device) it exits with [`IN_A_TERMINAL`] before GPUI
//! starts, and AppRun installs in a terminal instead, as it does when someone presses Use a Terminal.

mod flow;
mod pages;
mod view;
mod window;

use crate::shell::prefs;
use guesthouse_app_core::context::Context;
use guesthouse_app_core::log::{log_panics, write_log};
use guesthouse_app_core::payload_install::installed_program;
use guesthouse_app_core::settings::read_prefs;
use std::env;
use std::ffi::OsStr;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;

/// What the window exits with when the install is for a terminal: someone asked, or no window can
/// open here. AppRun opens one. `packaging/appimage/AppRun.sh` says the same.
pub const IN_A_TERMINAL: u8 = 75;
/// Where AppRun puts the AppImage's own libraries for the window, beside the payload, on a PC that
/// lacks them (`build-release.sh`'s installer-libs stage).
const APPIMAGE_LIBRARIES: &str = "installer-libs/lib";
/// And its fonts, which the window adds to the PC's (`window.rs`).
const APPIMAGE_FONTS: &str = "installer-libs/fonts";
const LIBRARY_PATH: &str = "LD_LIBRARY_PATH";
/// The installed app finds its folder by this, as the launcher sets it.
const PROGRAM_VARIABLE: &str = "GUESTHOUSE_PROGRAM";
const APP_PROGRAM: &str = "guesthouse";

/// What the window has to start with.
pub struct Start {
    pub context: Arc<Context>,
    pub payload: PathBuf,
    /// Variables nothing the window starts may have.
    pub keep_out: &'static [&'static str],
    pub look: prefs::Look,
}

/// The installer for the release in `payload`.
pub fn run(payload: &Path) -> ExitCode {
    let context = match Context::from_process() {
        Ok(context) => Arc::new(context),
        Err(failure) => {
            eprintln!("guesthouse: {failure}");
            return ExitCode::FAILURE;
        }
    };
    log_panics(&context);
    // Before anything of GPUI's: it panics where no window can open.
    if let Err(why) = guesthouse_ui::check_window() {
        eprintln!("guesthouse: the install window can't open here, so it's a terminal's: {why}");
        let _ = write_log(&context, &format!("installer: no window here, a terminal instead: {why}"));
        return ExitCode::from(IN_A_TERMINAL);
    }
    let keep_out = keep_out(payload, env::var_os(LIBRARY_PATH).as_deref());
    let look = prefs::look_here(&read_prefs(&context));
    ExitCode::from(window::run(Start { context, payload: payload.to_path_buf(), keep_out, look }))
}

/// The AppImage's own libraries, when AppRun put them first for the window: install.sh runs the PC's
/// own programs and the installed app takes the PC's own libraries, so neither may have them.
fn keep_out(payload: &Path, library_path: Option<&OsStr>) -> &'static [&'static str] {
    let first = library_path.and_then(|path| env::split_paths(path).next());
    let ours = payload.parent().map(|folder| folder.join(APPIMAGE_LIBRARIES));
    if first.is_some() && first == ours { &[LIBRARY_PATH] } else { &[] }
}

/// The installed app, started in a process group of its own so it stays when this one and the
/// AppImage are gone.
fn start_installed_app(keep_out: &[&str]) -> bool {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let folder = installed_program(&home);
    let mut app = Command::new(folder.join(APP_PROGRAM));
    for variable in keep_out {
        app.env_remove(variable);
    }
    app.env(PROGRAM_VARIABLE, &folder)
        .env_remove(crate::args::INSTALL_VARIABLE)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_appimages_libraries_are_kept_from_what_the_window_starts() {
        let payload = Path::new("/tmp/.mount_gh/payload");
        let ours = OsStr::new("/tmp/.mount_gh/installer-libs/lib:/opt/mine");
        assert_eq!(keep_out(payload, Some(ours)), [LIBRARY_PATH]);
    }

    #[test]
    fn someone_elses_library_path_is_left_alone() {
        let payload = Path::new("/tmp/.mount_gh/payload");
        assert!(keep_out(payload, Some(OsStr::new("/opt/mine"))).is_empty());
        assert!(keep_out(payload, None).is_empty());
    }
}

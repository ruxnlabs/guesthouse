//! Starting the app when the user logs in: a desktop file in the autostart folder, which every desktop
//! that follows the autostart specification runs. The same file the GTK app wrote.

use crate::args::AT_LOGIN;
use guesthouse_app_core::paths::Paths;
use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;

/// The desktop's id for the app, which its launcher entry and icon are named by.
pub const APP_ID: &str = "io.github.xnixy.Guesthouse";
const EXEC: &str = "Exec=";

/// The folder the app's own config folder is in, as `Paths` found it: never the process's own
/// variables, so a test's paths keep it in the test's folder.
fn config_home(paths: &Paths) -> PathBuf {
    paths.config.parent().map_or_else(|| paths.home.join(".config"), PathBuf::from)
}

fn autostart_file(paths: &Paths) -> PathBuf {
    config_home(paths).join("autostart").join(format!("{APP_ID}.desktop"))
}

/// How the installed launcher starts the app, which knows where the program was put. A build run from
/// where it was built has no launcher, and starts as it was started now.
fn exec_line(paths: &Paths) -> io::Result<String> {
    let launcher = paths.applications().join(format!("{APP_ID}.desktop"));
    let installed = fs::read_to_string(launcher).ok();
    let line = installed.as_deref().and_then(|text| text.lines().find(|line| line.starts_with(EXEC)));
    match line {
        Some(line) => Ok(line.to_owned()),
        None => Ok(format!("{EXEC}\"{}\"", env::current_exe()?.display())),
    }
}

pub fn starts_at_login(paths: &Paths) -> bool {
    autostart_file(paths).exists()
}

pub fn set_starts_at_login(paths: &Paths, wanted: bool) -> io::Result<()> {
    let file = autostart_file(paths);
    if !wanted {
        return match fs::remove_file(file) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    if let Some(folder) = file.parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(file, entry(&exec_line(paths)?))
}

fn entry(exec: &str) -> String {
    format!(
        "[Desktop Entry]\nType=Application\nName=Guesthouse\nIcon={APP_ID}\n{exec} {AT_LOGIN}\nTerminal=false\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_autostart_entry_starts_the_app_as_a_login() {
        let text = entry("Exec=/usr/bin/guesthouse");
        assert!(text.contains("\nExec=/usr/bin/guesthouse --at-login\n"));
        assert!(text.starts_with("[Desktop Entry]\n"));
    }
}

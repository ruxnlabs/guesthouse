//! A short log of the app's own life, `%LOCALAPPDATA%\Guesthouse\guest-app.log` for the tray's
//! process and `guest-window.log` for the window's: when it started, whether its tray icon went in,
//! and how it ended. The app has no console, so this is where a tray
//! that didn't show says why. Each start begins it afresh.

use std::io::Write;
use std::sync::Mutex;

static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);

/// Starts the log, emptying the last run's.
pub fn start(name: &str) {
    let Ok(base) = std::env::var("LOCALAPPDATA") else { return };
    let folder = std::path::Path::new(&base).join("Guesthouse");
    let _ = std::fs::create_dir_all(&folder);
    if let Ok(file) = std::fs::File::create(folder.join(name)) {
        *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    }
    say(&format!("started, version {}", crate::diagnostics::VERSION));
}

/// One line, with the seconds since 1970.
pub fn say(line: &str) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    if let Some(file) = FILE.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        let _ = writeln!(file, "{seconds} {line}");
    }
}

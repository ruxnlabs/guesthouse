//! Plasma's Steam switch, `guesthouse-steam-quiet`: the KWin script that minimizes Steam's windows
//! while a game runs. It is the account's own setting, and shown only under Plasma.

use crate::guest::which;
use std::env;
use std::process::{Command, Stdio};

const PROGRAM: &str = "guesthouse-steam-quiet";

/// On or off, or `None` where there is no such switch: not Plasma, or the program is not installed.
pub fn status() -> Option<bool> {
    let plasma = env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.contains("KDE"));
    let program = which(PROGRAM).filter(|_| plasma)?;
    let out = Command::new(program).arg("status").stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().ends_with(": on"))
}

/// Switches it, and returns what the program said.
pub fn set(on: bool) -> String {
    let word = if on { "on" } else { "off" };
    match Command::new(PROGRAM).arg(word).stdin(Stdio::null()).output() {
        Ok(out) => {
            let said = if out.stdout.is_empty() { out.stderr } else { out.stdout };
            String::from_utf8_lossy(&said).trim().to_owned()
        }
        Err(e) => format!("Not changed: {PROGRAM}: {e}"),
    }
}

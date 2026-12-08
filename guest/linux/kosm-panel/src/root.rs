//! What needs root: the window never runs as root, and asks `pkexec` to run its root half,
//! `kosm-panel-helper` (polkit action `com.ruxn.guesthouse.kosm-panel`), which checks all it is given.
//! The desktop asks for the administrator's password, so this blocks until someone answers.

use std::io::Write;
use std::process::{Command, Stdio};

const HELPER: &str = "/usr/libexec/guesthouse/kosm-panel-helper";
/// pkexec's own exit codes: 126 when the permission is not given (or the window asking is closed),
/// 127 when it can't ask at all.
const NOT_ALLOWED: [i32; 2] = [126, 127];

/// What the root half is asked for.
pub enum Ask {
    /// graphics.conf becomes this text.
    Graphics(String),
    /// FEX's system-wide rule on or off.
    Fex(bool),
}

/// Runs the root half and waits for it. `Err` is the line to show.
pub fn ask(what: Ask) -> Result<(), String> {
    let (args, text): (&[&str], _) = match &what {
        Ask::Graphics(text) => (&["graphics"], Some(text)),
        Ask::Fex(true) => (&["fex", "on"], None),
        Ask::Fex(false) => (&["fex", "off"], None),
    };
    let mut helper = Command::new("pkexec")
        .arg(HELPER)
        .args(args)
        .stdin(if text.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not ask for the administrator's permission: {e}"))?;
    // The helper reads the file only once it may run, and a write that finds the pipe full waits for
    // it. A helper that never started leaves a closed pipe, which its exit code speaks for.
    if let (Some(text), Some(mut stdin)) = (text, helper.stdin.take()) {
        let _ = stdin.write_all(text.as_bytes());
    }
    let out = helper.wait_with_output().map_err(|e| format!("Not changed: {e}"))?;
    outcome(out.status.code(), &String::from_utf8_lossy(&out.stderr))
}

/// What the helper's end means: its exit code (`None` when a signal ended it) and what it said.
fn outcome(code: Option<i32>, said: &str) -> Result<(), String> {
    match code {
        Some(0) => Ok(()),
        Some(code) if NOT_ALLOWED.contains(&code) => {
            Err("Not changed: the administrator's permission was not given.".to_owned())
        }
        code => {
            let said = said.trim();
            let code = code.unwrap_or(-1);
            Err(format!(
                "Not changed: {}",
                if said.is_empty() { format!("the helper ended with {code}") } else { said.to_owned() }
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helpers_end_in_words() {
        assert_eq!(outcome(Some(0), "noise"), Ok(()));
        for refused in [126, 127] {
            assert_eq!(
                outcome(Some(refused), "Error executing command as another user: Not authorized"),
                Err("Not changed: the administrator's permission was not given.".to_owned())
            );
        }
        assert_eq!(
            outcome(Some(2), "kosm-panel-helper: line 3 is neither a comment nor NAME = kosm|software\n"),
            Err("Not changed: kosm-panel-helper: line 3 is neither a comment nor NAME = kosm|software"
                .to_owned())
        );
        assert_eq!(outcome(Some(1), ""), Err("Not changed: the helper ended with 1".to_owned()));
        assert_eq!(outcome(None, " "), Err("Not changed: the helper ended with -1".to_owned()));
    }
}

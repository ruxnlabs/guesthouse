//! `guesthouse-vm mcp-agent` as `ruxn-mcp` starts it: a request on its input, one line on its output,
//! and an exit code that says nothing about how it went.

#![cfg(target_os = "linux")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A folder of its own under the target folder, gone after the test.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let machine = home.join("data/guesthouse/machines/work");
        fs::create_dir_all(&machine).unwrap();
        fs::create_dir_all(home.join("run")).unwrap();
        let settings =
            r#"{"name": "Work", "disk": "/d/work", "vars": "/v", "kind": "plain", "allow_mcp": true}"#;
        fs::write(machine.join("machine.json"), settings).unwrap();
        Self(home)
    }

    fn command(&self, words: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_guesthouse-vm"));
        command.args(words).env_clear().env("HOME", &self.0);
        command.env("XDG_DATA_HOME", self.0.join("data")).env("XDG_RUNTIME_DIR", self.0.join("run"));
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        command
    }

    /// Runs it with `input`, and the end of its input after that.
    fn asked(&self, words: &[&str], input: &str) -> Output {
        let mut child = self.command(words).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn an_answer_is_one_line_with_exit_code_0_and_wrong_words_are_2() {
    let home = Home::new("mcp-agent-answers");
    let request = "{\"op\": \"exec\", \"command\": \"id\"}\n";
    for (input, code) in
        [(request, "permission_denied"), ("nonsense\n", "invalid_argument"), ("", "invalid_argument")]
    {
        let done = home.asked(&["mcp-agent", "work"], input);
        assert_eq!(done.status.code(), Some(0));
        let line = String::from_utf8(done.stdout).unwrap();
        assert!(line.ends_with('\n') && line.matches('\n').count() == 1, "{line:?}");
        let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&answer["ok"], &answer["code"]), (&false.into(), &code.into()), "{answer}");
        assert!(done.stderr.is_empty(), "{}", String::from_utf8_lossy(&done.stderr));
    }
    let done = home.asked(&["mcp-agent", "nobody"], request);
    assert!(done.status.success() && String::from_utf8_lossy(&done.stdout).contains("not_found"));
    let done = home.asked(&["mcp-agent"], "");
    assert_eq!((done.status.code(), done.stdout.is_empty()), (Some(2), true));
}

#[test]
fn a_context_that_cannot_be_read_is_an_answer_too() {
    let home = Home::new("mcp-agent-context");
    let done = home.command(&["mcp-agent", "work"]).env("GUESTHOUSE_SLOT", "no slot").output().unwrap();
    assert_eq!(done.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&done.stdout).contains(r#""code":"error""#));
}

/// Its input stays open, so only the signal can end it.
#[test]
fn a_signal_ends_it_while_it_waits() {
    let home = Home::new("mcp-agent-signal");
    let mut child = home.command(&["mcp-agent", "work"]).spawn().unwrap();
    let input = child.stdin.take().unwrap();
    let pid = rustix::process::Pid::from_child(&child);
    // Not before it watches for one.
    let caught = |status: String| {
        let mask = status.lines().find_map(|line| line.strip_prefix("SigCgt:")).unwrap().trim().to_owned();
        u64::from_str_radix(&mask, 16).unwrap() & (1 << 14) != 0
    };
    let status = format!("/proc/{}/status", child.id());
    while !caught(fs::read_to_string(&status).unwrap()) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    let done = child.wait_with_output().unwrap();
    drop(input);
    assert_eq!(done.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&done.stdout).contains(r#""code":"cancelled""#));
}

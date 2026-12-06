//! guest/windows/agent.ps1, run for real on this PC's loopback with a token file of its own, asked the
//! way the host asks it: a line with the token and the script in Base64, and the answer until it closes.

use crate::{Scratch, guest_script, quote, shell, shell_command};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// PowerShell takes a while to start on a busy PC.
const STARTING: Duration = Duration::from_secs(60);
/// A display key nothing has, so the script names no display of this PC's.
const NO_VIDEO_KEY: &str = "HKCU:\\Software\\guesthouse-test-no-such-key";

fn base64(data: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let bytes = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let number = (u32::from(bytes[0]) << 16) | (u32::from(bytes[1]) << 8) | u32::from(bytes[2]);
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(char::from(LETTERS[((number >> (18 - 6 * at)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The agent, running, which is ended when this goes.
struct Agent {
    child: Child,
    port: u16,
    _scratch: Scratch,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Agent {
    fn start(shell: &str) -> Self {
        Self::start_with(shell, &guest_script("agent.ps1"), "")
    }

    /// The agent in `script`, started with these switches as well.
    fn start_with(shell: &str, script: &Path, switches: &str) -> Self {
        let scratch = Scratch::new();
        let token = scratch.path("token.txt");
        std::fs::write(&token, format!("{TOKEN}\r\n")).unwrap();
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap().port();
        let command = format!(
            "& {} -TokenFile {} -HostAddress 127.0.0.1 -ListenAddress 127.0.0.1 -Port {port} -VideoKey '{NO_VIDEO_KEY}' -AnyMachine {switches}",
            quote(script),
            quote(&token)
        );
        let child = shell_command(shell)
            .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", &command])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut agent = Self { child, port, _scratch: scratch };
        let until = Instant::now() + STARTING;
        let stream = loop {
            if let Some(status) = agent.child.try_wait().unwrap() {
                panic!("the agent ended before it listened: {status}");
            }
            assert!(Instant::now() < until, "the agent never listened");
            if let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) {
                break stream;
            }
            thread::sleep(Duration::from_millis(100));
        };
        // It listens before it compiles its port's reader, which can take seconds on a busy PC, and
        // answers nothing until then. A test that times a request starts once it has answered.
        let left = until.saturating_duration_since(Instant::now()).max(Duration::from_secs(1));
        assert_eq!(ask_on(stream, TOKEN, "Write-Output 'up'", left).trim(), "up", "the agent never answered");
        agent
    }

    fn ask(&self, token: &str, script: &str) -> String {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).unwrap();
        ask_on(stream, token, script, Duration::from_secs(30))
    }
}

/// The agent's answer on `stream`, until it closes. An agent that refuses closes it with nothing.
fn ask_on(mut stream: TcpStream, token: &str, script: &str, wait: Duration) -> String {
    stream.set_read_timeout(Some(wait)).unwrap();
    writeln!(stream, "{token} {}", base64(script.as_bytes())).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).expect("the agent closes the connection once it has answered");
    answer
}

#[test]
fn the_agent_runs_a_script_with_the_token_and_nothing_without_it() {
    let Some(shell) = shell() else { return };
    let agent = Agent::start(shell);
    assert_eq!(agent.ask(TOKEN, "Write-Output 'ran it'").trim(), "ran it");
    assert_eq!(agent.ask("ffffffffffffffffffffffffffffffff", "Write-Output 'ran it'"), "");
}

/// The host moves a guest to a new token by sending the agent a script that sets it, as
/// linux/app-core/src/token_change.rs does. The agent runs each request inside a function, so only a
/// name in the script's scope reaches its own token.
#[test]
fn a_request_moves_the_running_agent_to_a_new_token_only_in_the_scripts_scope() {
    let Some(shell) = shell() else { return };
    let agent = Agent::start(shell);
    let new = "fedcba9876543210fedcba9876543210";
    assert_eq!(agent.ask(TOKEN, &format!("$token = '{new}'; 'set'")).trim(), "set");
    assert_eq!(agent.ask(new, "Write-Output 'ran it'"), "", "a plain name is the request's own");
    assert_eq!(agent.ask(TOKEN, &format!("$script:token = '{new}'; 'set'")).trim(), "set");
    assert_eq!(agent.ask(new, "Write-Output 'ran it'").trim(), "ran it");
    assert_eq!(agent.ask(TOKEN, "Write-Output 'ran it'"), "");
}

#[test]
fn a_connection_that_sends_nothing_does_not_hold_up_the_next() {
    let Some(shell) = shell() else { return };
    let agent = Agent::start(shell);
    let idle: Vec<TcpStream> =
        (0..3).map(|_| TcpStream::connect((Ipv4Addr::LOCALHOST, agent.port)).unwrap()).collect();
    let started = Instant::now();
    assert_eq!(agent.ask(TOKEN, "Write-Output 'ran it'").trim(), "ran it");
    assert!(started.elapsed() < Duration::from_secs(5), "it waited {:?} behind them", started.elapsed());
    drop(idle);
}

/// A helper's start carries the helper in Base64, which makes a line of megabytes.
#[test]
fn a_line_of_megabytes_is_read_whole() {
    let Some(shell) = shell() else { return };
    let agent = Agent::start(shell);
    let script = format!("$helper = '{}'\nWrite-Output $helper.Length", "a".repeat(2 << 20));
    assert_eq!(agent.ask(TOKEN, &script).trim(), (2 << 20).to_string());
}

/// The service runs the agent with -RestartOnChange, and starts it again once it ends. It ends after
/// the request that changed its file has its answer, and not before.
#[test]
fn an_agent_run_by_the_service_ends_once_its_file_has_changed() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let file = scratch.path("agent.ps1");
    std::fs::copy(guest_script("agent.ps1"), &file).unwrap();
    let mut agent = Agent::start_with(shell, &file, "-RestartOnChange");
    let change = format!("Add-Content -LiteralPath {} -Value '# a newer agent'; 'changed'", quote(&file));
    assert_eq!(agent.ask(TOKEN, &change).trim(), "changed");
    let until = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = agent.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < until, "the agent didn't end for its new file");
        thread::sleep(Duration::from_millis(100));
    };
    assert!(status.success(), "{status}");
}

/// The task an older guest runs the agent from starts it once a boot: that agent goes on.
#[test]
fn an_agent_without_the_switch_goes_on_after_its_file_changed() {
    let Some(shell) = shell() else { return };
    let scratch = Scratch::new();
    let file = scratch.path("agent.ps1");
    std::fs::copy(guest_script("agent.ps1"), &file).unwrap();
    let mut agent = Agent::start_with(shell, &file, "");
    let change = format!("Add-Content -LiteralPath {} -Value '# a newer agent'; 'changed'", quote(&file));
    assert_eq!(agent.ask(TOKEN, &change).trim(), "changed");
    thread::sleep(Duration::from_secs(3));
    assert!(agent.child.try_wait().unwrap().is_none(), "the agent ended");
    assert_eq!(agent.ask(TOKEN, "'still here'").trim(), "still here");
}

#[test]
fn helper_scripts_clear_quit_file_and_bound_start_waits() {
    let stop = std::fs::read_to_string(guest_script("helper-stop.ps1")).unwrap();
    let stop_process_at = stop.find("Stop-ViewerHelper $helperName 2000").unwrap();
    let remove_at =
        stop.rfind("Remove-Item -LiteralPath 'C:\\ProgramData\\Guesthouse\\app-windows.quit'").unwrap();
    assert!(
        remove_at > stop_process_at,
        "helper-stop must remove app-windows.quit after the helper is stopped"
    );

    let app_start = std::fs::read_to_string(guest_script("app-windows-start.ps1")).unwrap();
    let clear_at =
        app_start.find("Remove-Item -LiteralPath 'C:\\ProgramData\\Guesthouse\\app-windows.quit'").unwrap();
    let task_start_at = app_start.find("Start-ViewerHelper -Name app-windows").unwrap();
    assert!(
        clear_at < task_start_at,
        "app-windows-start must remove app-windows.quit before starting the helper"
    );
    assert!(
        app_start.contains("-Deadline $helperDeadline"),
        "app-windows-start must keep to the host's wait"
    );
    let session = std::fs::read_to_string(guest_script("session.ps1")).unwrap();
    assert!(
        session.contains("if ((Get-HelperLeft $Deadline) -le $keptMs"),
        "a helper's start must bound its wait by the host's"
    );
}

#[test]
fn helper_start_and_stop_scripts_parse_cleanly() {
    let Some(shell) = shell() else { return };
    for name in [
        "helper-stop.ps1",
        "app-windows-start.ps1",
        "window-size-start.ps1",
        "clipboard-start.ps1",
        "files-start.ps1",
        "clipboard-ask.ps1",
        "window-size-ask.ps1",
    ] {
        let script = guest_script(name);
        let command = format!(
            "$errors = $null; [void][System.Management.Automation.Language.Parser]::ParseFile({}, [ref]$null, [ref]$errors); \
             if ($errors.Count -gt 0) {{ $errors | ForEach-Object {{ $_.Message }}; exit 1 }}; 'parsed'",
            quote(&script)
        );
        let said = crate::run(shell, &command);
        assert_eq!(said.last(), "parsed", "{name}: {said}");
        assert_eq!(said.code, Some(0), "{name}: {said}");
    }
}

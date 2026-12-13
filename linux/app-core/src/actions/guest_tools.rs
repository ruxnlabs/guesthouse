//! Guesthouse's own part of a Windows guest, as this app has it, at every start: the agent, the
//! service that runs it, the script that hands the agent over to that service, the helper Windows
//! starts in each user's session, and the uninstaller, with its entry in Apps & features
//! (`guest-tools.ps1`). A guest from before the service runs its
//! agent from a task, and is handed over to the service here, as is one whose service program this
//! app makes anew. The service's agent takes a new agent by ending itself. Either way the agent that
//! was asked goes within seconds, so the start waits for another one to answer before it asks the
//! guest anything else. The session's helper reaches only the service, so it takes the place of the
//! guest's older tasks once the service runs the new program: after a hand-over the script is sent
//! again for that. What the guest says goes to the log, and the start goes on with whichever agent
//! answers. One whose tools couldn't be brought up to date keeps the ones it had, and the start
//! says so. One with tools of a later version than this app, as Guesthouse Tools' setup run by hand
//! installs, keeps them too: the script leaves them, and the start says this app is the older one.

use super::Task;
use super::desktop::in_data;
use super::guest_upload::{put_big_file, quoted};
use crate::agent::guest_script;
use crate::failure::Result;
use crate::log::write_log;
use crate::text::base64_encode;
use crate::updates::VERSION;
use sha2::{Digest, Sha256};
use std::fs;
use std::time::Duration;

const SCRIPT: &str = "guest-tools.ps1";
/// What the script puts in Program Files, as the program folder keeps them:
/// Guesthouse's own program, which is the agent, the service and the session's helper, with
/// `agent.ps1`, which the service runs where the program won't, what the agent's scripts reach the
/// sessions by, what the agent's asks of the viewer's helpers show them their key with, and what the
/// helper runs in the session at the console. The viewer's helpers are the program's own. A build of the repo that hasn't built the program for
/// Windows can't send them, which is logged, and the guest keeps the tools it has.
pub(super) const FILES: [&str; 7] = [
    "guesthouse-guest.exe",
    "agent.ps1",
    "session.ps1",
    "helper-link.ps1",
    "console.ps1",
    "handover.ps1",
    "uninstall.ps1",
];
/// Guesthouse Tools' setup (guest/windows-tools), which installs all of the above with the window app
/// and the display driver where the build has one. Windows setup runs it from the install disc, signed
/// or not: a release packs it from what it built, or takes the signed one, and a build of the repo gets
/// it from guest/windows-tools/unsigned.sh.
pub(super) const TOOLS_SETUP: &str = "guesthouse-tools-setup.exe";
/// The guest's window and tray icon, about 30 MB: sent only where the guest's copy isn't this one, so
/// a start doesn't carry it each time. A build without it sends none, and a guest keeps the one it has.
const WINDOW_APP: &str = "guesthouse-guest-app.exe";
/// Where the window app lands before the script takes it. It is too long for one request, as the
/// agent's port takes a line of 32 MB at most, so it goes ahead of the script a piece at a time, under
/// this name in the data folder, which only SYSTEM and administrators may write. The script reads it
/// there and deletes it.
const WINDOW_APP_SENT: &str = "guesthouse-guest-app.exe.sent";
/// The scripts the console's work runs, which a guest keeps a copy of from its install: the one that sets
/// the basic display's mode, and the display driver's take-over. The script writes each only where
/// the guest has it.
const SETMODE: &str = "setmode.ps1";
const TAKE_OVER: &str = "take-over-display.ps1";
/// Copying the program and the services' hand-over's start take a few seconds.
const TOOLS_SECONDS: u64 = 120;
/// The answers after which a hand-over runs: one this start began, and one a start before began.
const HAND_OVER_UNDER_WAY: [&str; 2] = ["handing over", HANDOVER_RUNNING];
const HANDOVER_RUNNING: &str = "handover running";
/// What guest-tools.ps1 writes in handover.log before it starts a hand-over, which is then the last
/// line only if the hand-over wrote nothing of its own.
const HANDOVER_BEGUN: &str = " handing over";
/// What the hand-over writes last once the service runs the new program.
const HANDED_OVER: &str = " handed over";
/// The answers of a guest whose tools are this app's now.
const UP_TO_DATE: [&str; 3] = ["tools installed", "tools current", AGENT_UPDATED];
/// The answer of a guest whose tools are a later version than this app's, which it names.
const TOOLS_NEWER: &str = "tools newer ";
/// The service's agent ends itself for a new one after this answer.
const AGENT_UPDATED: &str = "agent updated";
/// What follows every answer: the process of the agent that ran it.
const AGENT_MARK: &str = "(agent ";
/// The service starts its agent again at once when it has ended itself to take its new file.
const NEW_AGENT_WAIT: Duration = Duration::from_secs(150);
/// handover.ps1's own waits, its `-AnswerSeconds` and `-UpSeconds`, which a test holds to the
/// script's: first for the request that started it to answer, then up to twice for an agent to
/// listen, a new program's under a service of its own and then the service's with it.
const HAND_OVER_ANSWER_SECONDS: u64 = 3;
const HAND_OVER_UP_SECONDS: u64 = 90;
/// What else a hand-over does: stopping and starting services, and giving a program back.
const HAND_OVER_SPARE_SECONDS: u64 = 60;
/// The longest a hand-over takes.
const HAND_OVER_WAIT: Duration =
    Duration::from_secs(HAND_OVER_ANSWER_SECONDS + 2 * HAND_OVER_UP_SECONDS + HAND_OVER_SPARE_SECONDS);
/// A start can find one hand-over a start before began, and then need one of its own.
const MOST_HAND_OVERS: usize = 2;
const NEW_AGENT_POLL: Duration = Duration::from_secs(1);
const ASK_SECONDS: u64 = 5;
const HANDOVER_TASK: &str = "guesthouse-handover";
/// The most of what the guest says that goes into the log.
const MOST_SAID: usize = 400;

/// What a start says when the guest's tools couldn't be brought up to date. The guest keeps the ones
/// it had, which this app's session work doesn't reach.
pub(super) const NOT_UPDATED: &str = "Guesthouse's tools in Windows could not be brought up to date, so \
     sharing the clipboard and files, app windows, the window's size and setting up the display may not \
     work. The log says why, and the next start tries again.";

/// What a start or the app says when the guest's tools, of version `has`, are later than this app.
/// They stay as they are, and everything else goes on as with this app's own.
pub fn newer_tools_note(has: &str) -> String {
    format!(
        "Windows has Guesthouse Tools {has}, which is newer than this Guesthouse ({VERSION}), so they were \
         left as they are. Update Guesthouse on this computer to {has} or later."
    )
}

/// The version a guest's answer says its later tools have.
fn newer_in_guest(said: &str) -> Option<String> {
    let rest = said.strip_prefix(TOOLS_NEWER)?;
    Some(rest.split(AGENT_MARK).next().unwrap_or_default().trim().to_owned())
}

/// Brings the guest's tools to this app's, and waits for the agent that comes of it. A guest left
/// with the tools it had is noted on the task, to be said once the start is done. A script this app
/// couldn't make is only logged, as the other steps' are: the guest never had it. Says whether the
/// guest has this app's tools now.
pub(super) fn keep_guest_tools(task: &mut Task) -> bool {
    let Some(mut said) = ask(task) else { return false };
    // The agent that answers while a hand-over runs may be one it goes on to stop, so only its end
    // says that an agent serves, and nothing else is asked of the guest before it. Once the service
    // runs the new program, the script goes again, for the session's helper to take the old tasks'
    // place, and that run may find a hand-over still to do.
    let mut hand_overs = 0;
    while HAND_OVER_UNDER_WAY.iter().any(|answer| said.starts_with(answer)) {
        hand_overs += 1;
        let handed_over = hand_over_ended(task);
        let next = if handed_over && hand_overs <= MOST_HAND_OVERS { ask(task) } else { None };
        let Some(next) = next else {
            task.tools_behind = true;
            return false;
        };
        said = next;
    }
    if let Some(has) = newer_in_guest(&said) {
        note(task, &format!("they are {has}'s, later than {VERSION}'s, so they stay as they are"));
        task.tools_newer = Some(has);
        return false;
    }
    task.tools_behind = !settled(task, &said);
    !task.tools_behind
}

/// Sends the script, logs the answer and gives it back trimmed, or logs why it couldn't be sent.
fn ask(task: &Task) -> Option<String> {
    match send(task) {
        Ok(said) => {
            note(task, &said);
            Some(said.trim().to_owned())
        }
        Err(failure) => {
            note(task, &failure.0);
            None
        }
    }
}

/// Whether the answer says the tools are this app's, and, after an agent that ends itself for its
/// new file, another has answered.
fn settled(task: &Task, said: &str) -> bool {
    if said.starts_with(AGENT_UPDATED)
        && let Some(old) = agent_process(said)
        && !wait_for_new_agent(task, old)
    {
        note(task, &format!("no agent answered within {} s", NEW_AGENT_WAIT.as_secs()));
        return false;
    }
    UP_TO_DATE.iter().any(|answer| said.starts_with(answer))
}

/// Waits for the hand-over, logs how it ended, and says whether the service runs the new program.
fn hand_over_ended(task: &Task) -> bool {
    match wait_for_hand_over(task) {
        Some(verdict) if verdict.ends_with(HANDOVER_BEGUN) => {
            note(task, "hand-over: it ended without saying how it went");
            false
        }
        Some(verdict) => {
            note(task, &format!("hand-over: {verdict}"));
            verdict.ends_with(HANDED_OVER)
        }
        None => {
            note(task, &format!("no end of the hand-over within {} s", HAND_OVER_WAIT.as_secs()));
            false
        }
    }
}

fn send(task: &Task) -> Result<String> {
    let folder = task.context.paths.guest_files();
    let mut script = String::from("$files = @{\n");
    for name in FILES {
        script += &format!(
            "    '{name}' = [Convert]::FromBase64String('{}')\n",
            base64_encode(&fs::read(folder.join(name))?)
        );
    }
    let window_app = folder.join(WINDOW_APP);
    let sent = in_data(WINDOW_APP_SENT);
    let mut sent_ahead = false;
    if let Ok(bytes) = fs::read(&window_app)
        && !guest_has(task, WINDOW_APP, &bytes)
    {
        sent_ahead = put_big_file(task, &window_app, &sent)?;
        if sent_ahead {
            script += &format!("    '{WINDOW_APP}' = [IO.File]::ReadAllBytes({})\n", quoted(&sent));
        } else {
            note(task, "the window app did not reach Windows, which keeps the one it has");
        }
    }
    script += "}\n";
    if sent_ahead {
        script +=
            &format!("Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue\n", quoted(&sent));
    }
    script += "$refresh = @{\n";
    let paths = &task.context.paths;
    for (name, local) in [
        (SETMODE.to_owned(), paths.guest_files().join(SETMODE)),
        (format!("idd\\{TAKE_OVER}"), paths.display_driver().join(TAKE_OVER)),
    ] {
        if let Ok(bytes) = fs::read(local) {
            script += &format!("    '{name}' = [Convert]::FromBase64String('{}')\n", base64_encode(&bytes));
        }
    }
    script += &format!("}}\n$version = '{VERSION}'\n{}", guest_script(task.context, SCRIPT)?);
    Ok(task.ask_guest(&script, TOOLS_SECONDS))
}

/// Whether the guest's program folder has the file with these bytes, by its SHA-256.
fn guest_has(task: &Task, name: &str, bytes: &[u8]) -> bool {
    let wanted: String = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
    let said = task.ask_guest(&has_script(name), ASK_SECONDS);
    said.trim().eq_ignore_ascii_case(&wanted)
}

fn has_script(name: &str) -> String {
    format!(
        "(Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $env:ProgramFiles 'Guesthouse\\{name}') -ea 0).Hash"
    )
}

fn note(task: &Task, said: &str) {
    let said: String =
        said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MOST_SAID).collect();
    let _ = write_log(task.context, &format!("{}: guest tools: {said}", task.machine.id));
}

/// The agent's process, which the script names after what it says.
fn agent_process(said: &str) -> Option<u32> {
    let rest = &said[said.rfind(AGENT_MARK)? + AGENT_MARK.len()..];
    rest.split(')').next()?.trim().parse().ok()
}

/// Until an agent other than `old` answers.
fn wait_for_new_agent(task: &Task, old: u32) -> bool {
    let end = task.now() + NEW_AGENT_WAIT;
    while task.now() < end {
        if task.ask_guest("$PID", ASK_SECONDS).trim().parse::<u32>().is_ok_and(|pid| pid != old) {
            return true;
        }
        task.sleep(NEW_AGENT_POLL);
    }
    false
}

/// What the hand-over said last, once an agent says it has finished.
fn wait_for_hand_over(task: &Task) -> Option<String> {
    let end = task.now() + HAND_OVER_WAIT;
    while task.now() < end {
        let said = task.ask_guest(&verdict_script(), ASK_SECONDS);
        let said = said.trim();
        if !said.is_empty() && said != HANDOVER_RUNNING {
            return Some(said.to_owned());
        }
        task.sleep(NEW_AGENT_POLL);
    }
    None
}

fn verdict_script() -> String {
    format!(
        "if (Get-ScheduledTask -TaskName {HANDOVER_TASK} -ea 0) {{ '{HANDOVER_RUNNING}' }} else {{ Get-Content -LiteralPath '{}' -Tail 1 -ea 0 }}",
        in_data("handover.log")
    )
}

#[cfg(test)]
#[path = "guest_tools_tests.rs"]
mod tests;

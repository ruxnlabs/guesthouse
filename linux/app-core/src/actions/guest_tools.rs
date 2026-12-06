//! Guesthouse's own part of a Windows guest, as this app has it, at every start: the agent, the
//! service that runs it, the script that hands the agent over to that service, the helper Windows
//! starts in each user's session, and the uninstaller, with its entry in Apps & features
//! (`guest-tools.ps1`). A guest from before the service runs its
//! agent from a task, and is handed over to the service here, as is one whose service program this
//! app makes anew. The service's agent takes a new agent by ending itself. Either way the agent that
//! was asked goes within seconds, so the start waits for another one to answer before it asks the
//! guest anything else. What the guest says goes to the log, and the start goes on with whichever
//! agent answers.

use super::Task;
use super::desktop::in_data;
use crate::agent::guest_script;
use crate::failure::Result;
use crate::log::write_log;
use crate::text::base64_encode;
use crate::updates::VERSION;
use std::fs;
use std::time::Duration;

const SCRIPT: &str = "guest-tools.ps1";
/// What the script puts in Program Files, as the program folder and the install disc keep them: the
/// service's sources and the session's helper's, which share how either tells the VM from a PC, with
/// what the agent's scripts reach the sessions by, what the viewer's helpers and the agent show each
/// other their key with, and what the helper runs in the session at the console.
pub(super) const FILES: [&str; 13] = [
    "agent.ps1",
    "agent-service.cs",
    "session-broker.cs",
    "session-pipes.cs",
    "session-windows.cs",
    "serial-controller.cs",
    "session-helper.cs",
    "session.ps1",
    "helper-link.ps1",
    "helper-proof.cs",
    "console.ps1",
    "handover.ps1",
    "uninstall.ps1",
];
/// The scripts the console's work runs, which a guest keeps a copy of from its install: the one that sets
/// the basic display's mode, and the display driver's take-over. The script writes each only where
/// the guest has it.
const SETMODE: &str = "setmode.ps1";
const TAKE_OVER: &str = "take-over-display.ps1";
/// The service's program is compiled in the guest, which takes a few seconds.
const TOOLS_SECONDS: u64 = 120;
/// The answers after which a hand-over runs: one this start began, and one a start before began.
const HAND_OVER_UNDER_WAY: [&str; 2] = ["handing over", HANDOVER_RUNNING];
const HANDOVER_RUNNING: &str = "handover running";
/// What guest-tools.ps1 writes in handover.log before it starts a hand-over, which is then the last
/// line only if the hand-over wrote nothing of its own.
const HANDOVER_BEGUN: &str = " handing over";
/// The service's agent ends itself for a new one after this answer.
const AGENT_UPDATED: &str = "agent updated";
/// What follows every answer: the process of the agent that ran it.
const AGENT_MARK: &str = "(agent ";
/// The hand-over gives the service's agent 90 seconds to listen before it gives the agent from
/// before back, which then starts as well.
const NEW_AGENT_WAIT: Duration = Duration::from_secs(150);
const NEW_AGENT_POLL: Duration = Duration::from_secs(1);
const ASK_SECONDS: u64 = 5;
const HANDOVER_TASK: &str = "guesthouse-handover";
/// The most of what the guest says that goes into the log.
const MOST_SAID: usize = 400;

/// Brings the guest's tools to this app's, and waits for the agent that comes of it.
pub(super) fn keep_guest_tools(task: &Task) {
    let said = send(task).unwrap_or_else(|failure| failure.0);
    note(task, &said);
    let said = said.trim();
    // The agent that answers while a hand-over runs may be one it goes on to stop, so only its end
    // says that an agent serves.
    if HAND_OVER_UNDER_WAY.iter().any(|answer| said.starts_with(answer)) {
        match wait_for_hand_over(task) {
            Some(verdict) if verdict.ends_with(HANDOVER_BEGUN) => {
                note(task, "hand-over: it ended without saying how it went")
            }
            Some(verdict) => note(task, &format!("hand-over: {verdict}")),
            None => note(task, &format!("no end of the hand-over within {} s", NEW_AGENT_WAIT.as_secs())),
        }
    } else if said.starts_with(AGENT_UPDATED)
        && let Some(old) = agent_process(said)
        && !wait_for_new_agent(task, old)
    {
        note(task, &format!("no agent answered within {} s", NEW_AGENT_WAIT.as_secs()));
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
    script += "}\n$refresh = @{\n";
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
    let end = task.now() + NEW_AGENT_WAIT;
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

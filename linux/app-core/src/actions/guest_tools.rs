//! Guesthouse's own part of a Windows guest, as this app has it, at every start: the agent, the
//! service that runs it, the script that hands the agent over to that service, and the uninstaller,
//! with its entry in Apps & features (`guest-tools.ps1`). A guest from before the service runs its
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
/// What the script puts in Program Files, as the program folder and the install disc keep them.
pub(super) const FILES: [&str; 4] = ["agent.ps1", "agent-service.cs", "handover.ps1", "uninstall.ps1"];
/// The scripts that tasks at sign-in run, which a guest keeps a copy of from its install: the one
/// that sets the basic display's mode, and the display driver's take-over. The script writes each
/// only where the guest has it, so a guest from before Program Files writes its results there.
const SETMODE: &str = "setmode.ps1";
const TAKE_OVER: &str = "take-over-display.ps1";
/// The service's program is compiled in the guest, which takes a few seconds.
const TOOLS_SECONDS: u64 = 120;
/// The answers after which another agent takes over: a hand-over this start began, one a start
/// before began, and a new agent the service's will end itself for.
const HANDING_OVER: &str = "handing over";
const NEW_AGENT_COMING: [&str; 3] = [HANDING_OVER, "handover running", "agent updated"];
/// What follows every answer: the process of the agent that ran it.
const AGENT_MARK: &str = "(agent ";
/// The hand-over gives the service's agent 90 seconds to listen before it gives the task's agent
/// back, which then starts as well.
const NEW_AGENT_WAIT: Duration = Duration::from_secs(150);
const NEW_AGENT_POLL: Duration = Duration::from_secs(1);
const ASK_SECONDS: u64 = 5;
const VERDICT_SECONDS: u64 = 40;
const HANDOVER_TASK: &str = "guesthouse-handover";
/// The most of what the guest says that goes into the log.
const MOST_SAID: usize = 400;

/// Brings the guest's tools to this app's, and waits for the agent that comes of it.
pub(super) fn keep_guest_tools(task: &Task) {
    let said = send(task).unwrap_or_else(|failure| failure.0);
    note(task, &said);
    if !NEW_AGENT_COMING.iter().any(|answer| said.trim().starts_with(answer)) {
        return;
    }
    let Some(old) = agent_process(&said) else { return };
    if !wait_for_new_agent(task, old) {
        note(task, &format!("no agent answered within {} s", NEW_AGENT_WAIT.as_secs()));
        return;
    }
    if said.trim().starts_with(HANDING_OVER) {
        let verdict = task.ask_guest(&verdict_script(), VERDICT_SECONDS);
        note(
            task,
            &format!("hand-over: {}", if verdict.trim().is_empty() { "nothing said" } else { &verdict }),
        );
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

/// What the hand-over said last, once it has finished.
fn verdict_script() -> String {
    format!(
        "for ($i = 0; $i -lt 30 -and (Get-ScheduledTask -TaskName {HANDOVER_TASK} -ea 0); $i++) {{ Start-Sleep 1 }}; \
         Get-Content -LiteralPath '{}' -Tail 1 -ea 0",
        in_data("handover.log")
    )
}

#[cfg(test)]
#[path = "guest_tools_tests.rs"]
mod tests;

//! A machine that runs on through an update of the app has its tools brought to the new build's, once.

use super::*;
use crate::actions::guest_tools::FILES;
use crate::actions::tests::{machine, plain_task_context};
use crate::agent::stand_in::ScriptedAgent;
use crate::machine::Kind;
use crate::monitor::MAIN_SOCKET;
use crate::settings::write_json;
use crate::slots;
use crate::started_on::{NOTE_FILE, StartedOn, read};
use crate::testing::Scratch;
use std::fs;
use std::sync::Arc;

/// What the guest was asked, how it went, and what the log says, with the guest answering so.
struct Run {
    asked: Vec<String>,
    kept: Kept,
    log: String,
    context: Context,
    machine: Machine,
}

fn context_with(scratch: &Scratch, answers: &[&str]) -> (Context, Machine, Arc<ScriptedAgent>) {
    let mut context = plain_task_context(scratch);
    scratch.write("program/guest/guest-tools.ps1", "keep the tools");
    scratch.write("program/guest/logon-secret.ps1", "move the secret");
    scratch.write("program/guest/guest-rights.ps1", "put the rights right");
    for name in FILES {
        scratch.write(&format!("program/guest/{name}"), format!("the {name}"));
    }
    let agent = Arc::new(ScriptedAgent::answering(answers));
    context.agent = agent.clone();
    let vm = machine(&context);
    crate::agent::make_token(&context, &vm).unwrap();
    (context, vm, agent)
}

fn kept(scratch: &Scratch, answers: &[&str], note: Option<StartedOn>) -> Run {
    let (context, machine, agent) = context_with(scratch, answers);
    if let Some(note) = note {
        write_json(&machine.folder(&context).join(NOTE_FILE), &note).unwrap();
    }
    let kept = keep_running_tools(&context, &machine, slots::number(2));
    let asked = agent.requests.lock().unwrap().iter().map(|(_, _, script)| script.clone()).collect();
    let log = fs::read_to_string(context.paths.log_file()).unwrap_or_default();
    Run { asked, kept, log, context, machine }
}

fn older() -> StartedOn {
    StartedOn { app: "0.0.1".into(), driver: "620.10".into(), display: "a".into() }
}

#[test]
fn a_machine_with_this_builds_tools_costs_one_question() {
    let scratch = Scratch::new();
    let run = kept(&scratch, &[&format!("version {VERSION}\r\n")], Some(older()));
    assert_eq!(run.kept, Kept::Current);
    assert_eq!(run.asked, [VERSION_SCRIPT]);
    // The note says so now, so the next look asks nothing.
    assert_eq!(read(&run.context, &run.machine).unwrap(), StartedOn { app: VERSION.into(), ..older() });
    assert!(!owed(&run.context, &run.machine));
}

/// The folder's rights and then the tools, as a start sends them, and the note names this build
/// with the drivers the machine started with, which still wait for its next start.
#[test]
fn older_tools_are_brought_as_a_start_brings_them() {
    let scratch = Scratch::new();
    let run =
        kept(&scratch, &["version 0.0.1", "rights kept", "agent updated (agent 7)", "8"], Some(older()));
    assert_eq!(run.kept, Kept::Updated);
    assert_eq!(run.asked.len(), 4, "{:?}", run.asked);
    assert_eq!(run.asked[1], "move the secret\nput the rights right");
    assert!(run.asked[2].starts_with("$files = @{\n") && run.asked[2].ends_with("keep the tools"));
    assert_eq!(run.asked[3], "$PID", "the new agent is waited for");
    assert!(run.log.contains("x: guest tools: it runs on with 0.0.1's tools, so Guesthouse"), "{}", run.log);
    assert!(run.log.contains("guest rights: rights kept"), "{}", run.log);
    assert!(run.log.contains("x: guest tools: agent updated (agent 7)"), "{}", run.log);
    let noted = read(&run.context, &run.machine).unwrap();
    assert_eq!(noted, StartedOn { app: VERSION.into(), ..older() });
    assert!(!owed(&run.context, &run.machine));
}

/// A guest with no entry in Apps & features says the word alone, and gets the tools.
#[test]
fn tools_that_name_no_version_are_brought() {
    let scratch = Scratch::new();
    let run = kept(&scratch, &["version \r\n", "rights kept", "tools installed (agent 7)"], None);
    assert_eq!(run.kept, Kept::Updated);
    assert!(run.log.contains("it runs on with tools that name no version"), "{}", run.log);
    // A machine started before notes gets one naming the build alone.
    assert_eq!(
        read(&run.context, &run.machine).unwrap(),
        StartedOn { app: VERSION.into(), ..Default::default() }
    );
}

#[test]
fn a_guest_whose_agent_is_silent_is_sent_nothing() {
    let scratch = Scratch::new();
    let run = kept(&scratch, &[], Some(older()));
    assert_eq!(run.kept, Kept::NoAnswer);
    assert_eq!(run.asked.len(), 1);
    assert_eq!(read(&run.context, &run.machine).unwrap(), older());
    assert!(owed(&run.context, &run.machine), "a later look tries again");
}

/// Tools that couldn't be brought leave the note as it was, so the window still says the next start
/// brings them.
#[test]
fn tools_left_behind_leave_the_note() {
    let scratch = Scratch::new();
    let run = kept(&scratch, &["version 0.0.1", "rights kept", "FAILED: no room (agent 7)"], Some(older()));
    assert_eq!(run.kept, Kept::Behind);
    assert!(run.log.contains("x: guest tools: FAILED: no room (agent 7)"), "{}", run.log);
    assert_eq!(read(&run.context, &run.machine).unwrap(), older());
    assert!(owed(&run.context, &run.machine));
}

/// Tools of a later version than this build's, as Guesthouse Tools' setup run by hand installs, are
/// sent nothing, and the note stays, so the window still says what a start would bring.
#[test]
fn later_tools_are_sent_nothing() {
    let scratch = Scratch::new();
    let run = kept(&scratch, &["version 99.0.0\r\n"], Some(older()));
    assert_eq!(run.kept, Kept::Newer("99.0.0".into()));
    assert_eq!(run.asked, [VERSION_SCRIPT]);
    assert!(run.log.contains("x: guest tools: it runs with 99.0.0's, later than"), "{}", run.log);
    assert_eq!(read(&run.context, &run.machine).unwrap(), older());
}

/// Every question goes to the agent of the machine's own VM, whatever slot the app's process has.
#[test]
fn the_guest_is_asked_through_its_own_slot() {
    let scratch = Scratch::new();
    let (context, machine, agent) = context_with(&scratch, &[&format!("version {VERSION}")]);
    keep_running_tools(&context, &machine, slots::number(2));
    let monitors: Vec<_> =
        agent.requests.lock().unwrap().iter().map(|(monitor, _, _)| monitor.clone()).collect();
    assert_eq!(monitors, [context.run_folder(Some(slots::number(2))).join(MAIN_SOCKET)]);
}

#[test]
fn only_a_windows_machine_without_this_builds_note_is_owed() {
    let scratch = Scratch::new();
    let (context, windows, _) = context_with(&scratch, &[]);
    assert!(owed(&context, &windows), "no note: started by a build from before notes");
    let file = windows.folder(&context).join(NOTE_FILE);
    write_json(&file, &older()).unwrap();
    assert!(owed(&context, &windows));
    write_json(&file, &StartedOn { app: VERSION.into(), ..older() }).unwrap();
    assert!(!owed(&context, &windows));
    write_json(&file, &older()).unwrap();
    let plain = Machine { kind: Kind::Plain, ..windows.clone() };
    assert!(!owed(&context, &plain));
    let installing = Machine { installing: true, ..windows };
    assert!(!owed(&context, &installing));
}

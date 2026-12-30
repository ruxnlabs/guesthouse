//! A recipe's steps in an Ubuntu guest, over SSH as root. Every command is a fixed text from here, and
//! the steps are data on stdin: `guest/linux/recipe/run.sh` goes in as a file and is run with a word, and the
//! job it reads is a file of lines, so a package name or a script of a recipe is never read by a shell as
//! anything but a name or a file to run.

use super::{STEP_MINUTES, Stopped, encoded, heartbeat_seconds, numbered_steps, show, stuck};
use crate::actions::Task;
use crate::guest_shell::ShellAnswer;
use crate::linux::guest_sources;
use crate::recipe::Chosen;
use std::fs;
use std::time::Duration;

const RUNNER_FILE: &str = "recipe/run.sh";
const FOLDER: &str = "/var/lib/guesthouse-recipe";
pub(super) const PUT_RUNNER: &str =
    "umask 077 && mkdir -p /var/lib/guesthouse-recipe && cat > /var/lib/guesthouse-recipe/run.sh";
pub(super) const PUT_JOB: &str =
    "umask 077 && mkdir -p /var/lib/guesthouse-recipe && cat > /var/lib/guesthouse-recipe/job";
pub(super) const READY: &str = "sh /var/lib/guesthouse-recipe/run.sh ready";
pub(super) const STOP: &str = "sh /var/lib/guesthouse-recipe/run.sh stop /var/lib/guesthouse-recipe";
/// What the runner says once nothing of a step is left, on a line of its own.
const STOPPED: &str = "STOPPED";
/// The start of a line that only says the step is doing something. They come before the step's own words.
pub(super) const ALIVE: &str = "GUESTHOUSE_RECIPE_ALIVE";
const QUICK_SECONDS: u64 = 60;
/// The first boot builds a desktop and a driver and then restarts, and the guest is not up for steps
/// until it has.
const UP_MINUTES: u64 = 90;
const UP_POLL: Duration = Duration::from_secs(10);
const WAITING: &str = "Waiting for Ubuntu to finish its first boot";
const COPYING: &str = "Copying the recipe to the guest";
const UPDATING: &str = "Updating the package lists";

fn answer_text(answer: &ShellAnswer) -> String {
    match answer {
        ShellAnswer::Unreachable(said) => format!("The guest could not be reached. {}", spoken(said)),
        ShellAnswer::TimedOut => "It did not answer in time.".to_owned(),
        ShellAnswer::Ran { status, output } => match spoken(output) {
            said if said.is_empty() => format!("It stopped with status {status}."),
            said => said,
        },
    }
}

/// Whether this line is a whole sign of life: the word, a space and a number, and nothing else.
fn is_beat(line: &str) -> bool {
    line.strip_prefix(ALIVE)
        .and_then(|rest| rest.strip_prefix(' '))
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// What a step said, without the lines that are signs of life. A line that only has the word in it is the
/// step's own, and stays.
pub(super) fn spoken(output: &str) -> String {
    let mut lines: Vec<&str> = output.lines().collect();
    // Only the end of a long answer is kept, which can begin in the middle of one of several of them.
    if let [first, second, ..] = lines[..] {
        let number = first.rsplit(' ').next().unwrap_or(first);
        let whole = format!("{ALIVE} {number}");
        if is_beat(second) && is_beat(&whole) && whole.ends_with(first) {
            lines.remove(0);
        }
    }
    lines.retain(|line| !is_beat(line));
    lines.join("\n").trim().to_owned()
}

fn succeeded(answer: &ShellAnswer) -> bool {
    matches!(answer, ShellAnswer::Ran { status: 0, .. })
}

/// Asks until the guest answers with success, or its time is up. SSH not being there yet, and a first
/// boot not being over, are both the same to the host: not yet.
fn until(task: &Task, what: &str, command: &str, input: &[u8], end: Duration) -> Result<(), Stopped> {
    loop {
        if task.pid().is_none() {
            return Err(Stopped::new(what, "The machine is not running."));
        }
        let answer = task.context.ask_shell(&task.machine, command, input, QUICK_SECONDS);
        if succeeded(&answer) {
            return Ok(());
        }
        if task.now() >= end {
            return Err(Stopped::new(
                what,
                format!("The guest was not ready in {UP_MINUTES} minutes. {}", answer_text(&answer)),
            ));
        }
        task.sleep(UP_POLL);
    }
}

/// The job: a line for each step, with a package's name as it is and a script in Base64.
fn job(chosen: &Chosen) -> String {
    let mut text = String::new();
    for (number, kind, value) in numbered_steps(chosen) {
        let line = match kind {
            "package" => format!("step {number} apt {value}\n"),
            _ => format!("step {number} script {}\n", encoded(value)),
        };
        text.push_str(&line);
    }
    text
}

/// Runs a step for as long as the guest hears of it doing something, and ends it in the guest once it has
/// done nothing for `minutes`.
fn ask_step(task: &Task, what: &str, words: &str, minutes: u64) -> Result<(), Stopped> {
    let command = format!("sh {FOLDER}/run.sh {words} {}", heartbeat_seconds(minutes));
    match task.context.ask_shell_while_heard(&task.machine, &command, minutes * 60) {
        ShellAnswer::Ran { status: 0, .. } => Ok(()),
        ShellAnswer::TimedOut => Err(Stopped::new(what, stuck(minutes, || stop(task)))),
        answer => Err(Stopped::new(what, answer_text(&answer))),
    }
}

/// Ends the step in the guest. Says yes only when the guest says that nothing of it is left.
fn stop(task: &Task) -> bool {
    match task.context.ask_shell(&task.machine, STOP, b"", QUICK_SECONDS) {
        ShellAnswer::Ran { status: 0, output } => output.lines().any(|line| line.trim() == STOPPED),
        _ => false,
    }
}

pub(super) fn run(task: &mut Task, chosen: &Chosen) -> Result<(), Stopped> {
    let names = chosen.recipe.step_names();
    if !task.machine.has_ssh_key(task.context) {
        return Err(Stopped::new(
            COPYING,
            "This machine has no SSH key of its own, so nothing can be run in it.",
        ));
    }
    let runner = fs::read(guest_sources(task.context).join(RUNNER_FILE))
        .map_err(|error| Stopped::new(COPYING, format!("The recipe's runner is missing: {error}")))?;
    let end = task.now() + Duration::from_secs(UP_MINUTES * 60);
    task.step(WAITING);
    until(task, WAITING, PUT_RUNNER, &runner, end)?;
    until(task, WAITING, READY, b"", end)?;
    task.step(COPYING);
    let put = task.context.ask_shell(&task.machine, PUT_JOB, job(chosen).as_bytes(), QUICK_SECONDS);
    if !succeeded(&put) {
        return Err(Stopped::new(COPYING, answer_text(&put)));
    }
    let step_minutes = u64::from(chosen.recipe.steps.step_minutes.unwrap_or(STEP_MINUTES));
    if !chosen.recipe.steps.packages.is_empty() {
        task.step(UPDATING);
        ask_step(task, UPDATING, "prepare", step_minutes)?;
    }
    for (number, _, _) in numbered_steps(chosen) {
        let name = &names[number - 1];
        show(task, chosen, number, name);
        ask_step(task, name, &format!("run {number}"), step_minutes)?;
    }
    Ok(())
}

//! A machine's snapshots from a terminal: what is there, taking one, going back to one, and deleting
//! one, each refused where the app's Snapshots page refuses it. Going back with no snapshot named is to
//! the one taken before a start that failed. What a start does by itself is in
//! [`crate::auto_snapshot`], and it holds here as it does for the app's Start, as both run the same task.

use super::json_out::Output;
use super::run_task_with;
use crate::auto_snapshot::RestorePoint;
use crate::context::Context;
use crate::failure::{Failure, Result};
use crate::machine::Machine;
use crate::native_limits::check_snapshots;
use crate::snapshots::{Snapshot, list_snapshots, stays_in_going_back};
use crate::system_drive::needs_image;
use crate::tasks::{State, status};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use serde_json::{Map, Value, json};
use std::io::Write;

/// What a failed start tells, to say how to go back.
pub(super) fn offer(machine: &Machine, point: &RestorePoint) -> String {
    let (id, name) = (&machine.id, &point.name);
    let offered = if point.automatic {
        format!("Guesthouse took a snapshot before it, {name}. guesthouse-vm go-back {id} goes back to it.")
    } else {
        format!(
            "It started from the snapshot {name}, which it had gone back to. guesthouse-vm go-back {id} goes \
             back to it again."
        )
    };
    format!("{offered}{}", also_stays(machine))
}

/// What going back doesn't reach, as a sentence more after another. Empty if there is nothing.
fn also_stays(machine: &Machine) -> String {
    match stays_in_going_back(machine) {
        none if none.is_empty() => none,
        stays => format!(" {stays}"),
    }
}

fn when(taken: i64) -> String {
    Timestamp::from_second(taken).map_or_else(
        |_| String::new(),
        |time| time.to_zoned_datetime(TimeZone::system()).strftime("%-d %B %Y, %H:%M").to_string(),
    )
}

fn snapshot_json(snapshot: &Snapshot) -> Value {
    json!({
        "tag": snapshot.tag,
        "name": snapshot.name,
        "taken": snapshot.taken,
        "automatic": snapshot.automatic,
    })
}

pub(super) fn list(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    let found = list_snapshots(context, machine);
    if out.is_json() {
        let items: Vec<Value> = found.iter().map(snapshot_json).collect();
        let unsupported = check_snapshots(machine).err().map(|refused| refused.0);
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshots": items,
            "unsupported_reason": unsupported,
        }));
    }
    let mut plain = out.plain();
    if found.is_empty() {
        let why =
            check_snapshots(machine).map_or_else(|refused| format!(" {}", refused.0), |()| String::new());
        return Ok(writeln!(plain, "{} has no snapshots.{why}", machine.name)?);
    }
    for snapshot in found {
        let by = if snapshot.automatic { "  (taken by Guesthouse before a start)" } else { "" };
        writeln!(plain, "{}: {} [{}]{by}", when(snapshot.taken), snapshot.name, snapshot.tag)?;
    }
    Ok(())
}

pub(super) fn go_back(context: &Context, machine: &Machine, yes: bool, out: &mut Output<'_>) -> Result<()> {
    needs_image(machine, SNAPSHOTS)?;
    let found = status(context, machine);
    let Some(point) = found.restore_point else {
        return Err(Failure(format!(
            "{} has no start that failed after a snapshot to go back to.",
            machine.name
        )));
    };
    if found.state != State::Off || found.busy {
        return Err(Failure::new("The VM must be off to go back."));
    }
    let snap_val = json!({"tag": point.tag, "name": point.name, "automatic": point.automatic});
    if !yes {
        let message = format!(
            "Everything done on {} since {} is lost: files, programs and changes to the guest. Other \
             snapshots stay.{} This cannot be undone. Run it again with --yes to go on.",
            machine.name,
            point.name,
            also_stays(machine)
        );
        let mut fields = Map::new();
        fields.insert("id".to_owned(), json!(machine.id));
        fields.insert("name".to_owned(), json!(machine.name));
        fields.insert("snapshot".to_owned(), snap_val);
        return out.confirm(fields, message);
    }
    let ended = run_task_with(context, machine, "go_back", &[point.tag], true, out)?.unwrap_or_default();
    if !ended.error.is_empty() {
        return Err(Failure(ended.error));
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshot": snap_val,
        }));
    }
    Ok(writeln!(out.plain(), "{} is back at {}.", machine.name, point.name)?)
}

const SHUT_DOWN_FIRST: &str = "Shut the VM down first.";
const NOT_INSTALLED: &str = "Its install has not finished.";
const SNAPSHOTS: &str = "Its snapshots can't be used or changed";
const ASK_AGAIN: &str = "Run it again with --yes to go on.";

/// Snapshots change only while the machine is off, with nothing at work on it, and installed, as on
/// the app's page. A throwaway's run is the machine running.
fn can_change(context: &Context, machine: &Machine) -> Result<()> {
    needs_image(machine, SNAPSHOTS)?;
    check_snapshots(machine)?;
    if machine.installing {
        return Err(Failure::new(NOT_INSTALLED));
    }
    let found = status(context, machine);
    if found.state != State::Off || found.busy {
        return Err(Failure::new(SHUT_DOWN_FIRST));
    }
    Ok(())
}

/// The snapshot by its tag, or by its name when only one has it.
fn named(context: &Context, machine: &Machine, said: &str) -> Result<Snapshot> {
    let all = list_snapshots(context, machine);
    if let Some(found) = all.iter().find(|snapshot| snapshot.tag == said) {
        return Ok(found.clone());
    }
    let mut called: Vec<Snapshot> = all.into_iter().filter(|snapshot| snapshot.name == said).collect();
    match called.len() {
        1 => Ok(called.remove(0)),
        0 => Err(Failure(format!("{} has no snapshot called {said}. snapshots lists them.", machine.name))),
        _ => Err(Failure(format!(
            "{} snapshots are called {said}. Give its tag, in brackets in snapshots.",
            called.len()
        ))),
    }
}

/// Runs a snapshot task to its end, and says what it did or why not.
fn run(
    context: &Context,
    machine: &Machine,
    action: &str,
    argument: &str,
    out: &mut Output<'_>,
) -> Result<()> {
    let ended = run_task_with(context, machine, action, &[argument.to_owned()], true, out)?;
    match ended.map(|found| found.error).unwrap_or_default() {
        error if error.is_empty() => Ok(()),
        error => Err(Failure(error)),
    }
}

/// A throwaway's clean state, started once with its changes kept: see
/// [`crate::actions::clean_state`].
pub(super) fn refresh_clean(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    can_change(context, machine)?;
    if !machine.throwaway {
        return Err(Failure::new("Only a throwaway has a clean state to refresh."));
    }
    run(context, machine, crate::actions::clean_state::REFRESH_CLEAN_TASK, "", out)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "refreshed": true,
        }));
    }
    Ok(writeln!(out.plain(), "{} starts from its refreshed clean state now.", machine.name)?)
}

pub(super) fn take(context: &Context, machine: &Machine, name: &str, out: &mut Output<'_>) -> Result<()> {
    can_change(context, machine)?;
    if let Some(cost) = crate::snapshots::raw_cost(machine) {
        writeln!(out.progress(), "{cost}")?;
    }
    run(context, machine, "take_snapshot", name, out)?;
    let trimmed = name.trim();
    if out.is_json() {
        let tag = list_snapshots(context, machine)
            .into_iter()
            .rev()
            .find(|snapshot| snapshot.name == trimmed)
            .map(|snapshot| snapshot.tag);
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshot": trimmed,
            "tag": tag,
        }));
    }
    Ok(writeln!(out.plain(), "{} has a snapshot called {trimmed}.", machine.name)?)
}

pub(super) fn go_back_to(
    context: &Context,
    machine: &Machine,
    said: &str,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    can_change(context, machine)?;
    let snapshot = named(context, machine, said)?;
    if !yes {
        let message = format!(
            "Everything done on {} since {} is lost: files, programs and changes to the guest. Other \
             snapshots stay.{} This cannot be undone. {ASK_AGAIN}",
            machine.name,
            when(snapshot.taken),
            also_stays(machine)
        );
        let mut fields = Map::new();
        fields.insert("id".to_owned(), json!(machine.id));
        fields.insert("name".to_owned(), json!(machine.name));
        fields.insert("snapshot".to_owned(), snapshot_json(&snapshot));
        return out.confirm(fields, message);
    }
    run(context, machine, "go_back", &snapshot.tag, out)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "snapshot": snapshot_json(&snapshot),
        }));
    }
    Ok(writeln!(out.plain(), "{} is back at {}.", machine.name, snapshot.name)?)
}

pub(super) fn delete(
    context: &Context,
    machine: &Machine,
    said: &str,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    can_change(context, machine)?;
    let snapshot = named(context, machine, said)?;
    if !yes {
        let message = format!(
            "You can no longer go back to {} once it is deleted. {} stays as it is now. {ASK_AGAIN}",
            snapshot.name, machine.name
        );
        let mut fields = Map::new();
        fields.insert("id".to_owned(), json!(machine.id));
        fields.insert("name".to_owned(), json!(machine.name));
        fields.insert("snapshot".to_owned(), snapshot_json(&snapshot));
        return out.confirm(fields, message);
    }
    run(context, machine, "delete_snapshot", &snapshot.tag, out)?;
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "deleted": true,
            "snapshot": snapshot_json(&snapshot),
        }));
    }
    Ok(writeln!(out.plain(), "{} is deleted.", snapshot.name)?)
}

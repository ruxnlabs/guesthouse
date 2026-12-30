//! `duplicate`, `export` and `import`: a copy of a machine, here or on another PC, by the same calls as
//! the app's.

use super::json_out::Output;
use super::{args::NEW_LEASE, pick::find, run_task_with, stop_with};
use crate::context::Context;
use crate::duplicate::{
    DELETE_WORD, DUPLICATE_TASK, DuplicatePlan, THROWAWAY_WORD, copy_name, plan_duplicate, sweep_abandoned,
};
use crate::export::{EXPORT_TASK, plan_export};
use crate::failure::{Failure, Result};
use crate::lease;
use crate::machine::{Machine, load, load_all, sorted_names};
use crate::tasks::{State, status};
use crate::vmm_backend::VmmBackend;
use serde_json::{Map, json};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// The `reason` a program is told why there can't be a copy that goes by itself.
const ELSEWHERE: &str = "disk_elsewhere";

/// Reads newly logged copy ids written by `duplicate` since `log_offset`.
fn logged_copy_ids(context: &Context, source_id: &str, log_offset: u64) -> Vec<String> {
    let Ok(mut file) = File::open(context.paths.log_file()) else {
        return Vec::new();
    };
    let Ok(len) = file.metadata().map(|meta| meta.len()) else {
        return Vec::new();
    };
    let start = if len < log_offset { 0 } else { log_offset };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut data = Vec::new();
    if file.read_to_end(&mut data).is_err() {
        return Vec::new();
    }
    let shown_source = guesthouse_basics::text::shown(source_id, true);
    let prefix = format!("{shown_source} was copied to ");
    let text = String::from_utf8_lossy(&data);
    let mut seen = HashSet::new();
    text.lines()
        .filter_map(|line| {
            let (_clock, rest) = line.split_once(' ')?;
            let id = rest.strip_prefix(&prefix)?;
            (!id.is_empty()
                && !id.starts_with('.')
                && !id.contains('/')
                && !id.contains('\\')
                && seen.insert(id.to_owned()))
            .then(|| id.to_owned())
        })
        .collect()
}

/// Resolves the actual machine created by the duplicate task, since the background task sweeps
/// abandoned copies and replans before creating the copy.
fn resolve_copy(
    context: &Context,
    source: &Machine,
    planned: &Machine,
    before_ids: &HashSet<String>,
    log_offset: u64,
    lease: Option<&str>,
) -> Result<Machine> {
    // Only the copy has it, unless somebody has made it one to keep already.
    if let Some(lease) = lease
        && let Some(copy) = load_all(context)
            .0
            .into_iter()
            .find(|machine| matches!(lease::of(context, machine), Ok(Some(its)) if its == lease))
    {
        return Ok(copy);
    }
    let mut logged_matches = logged_copy_ids(context, &source.id, log_offset)
        .into_iter()
        .filter(|id| !before_ids.contains(id))
        .filter_map(|id| load(context, &id).ok())
        .filter(|machine| machine.name == planned.name);
    if let Some(first) = logged_matches.next() {
        let extra = logged_matches.count();
        if extra > 0 {
            return Err(Failure(format!(
                "Could not identify the created copy of {}: found {} new copies named {}.",
                source.name,
                extra + 1,
                planned.name
            )));
        }
        return Ok(first);
    }

    let (machines, _) = load_all(context);
    let mut created = machines
        .into_iter()
        .filter(|machine| !before_ids.contains(&machine.id) && machine.name == planned.name);
    let Some(first) = created.next() else {
        return Err(Failure(format!("Could not find the created copy {} of {}.", planned.name, source.name)));
    };
    let extra = created.count();
    if extra > 0 {
        return Err(Failure(format!(
            "Could not identify the created copy of {}: found {} new copies named {}.",
            source.name,
            extra + 1,
            planned.name
        )));
    }
    Ok(first)
}

/// What the copy is to be.
pub(super) struct Copy<'a> {
    pub name: Option<&'a str>,
    pub throwaway: bool,
    pub delete: bool,
    /// Its lease, or [`NEW_LEASE`].
    pub lease: Option<&'a str>,
}

/// The machine that is called this, or with a lease only the copy of this id that has it.
pub(super) fn found(context: &Context, name: &str, lease: Option<&str>) -> Result<Machine> {
    lease.map_or_else(|| find(context, name), |lease| leased(context, name, lease))
}

fn leased(context: &Context, id: &str, lease: &str) -> Result<Machine> {
    lease::find(context, id, lease)?.ok_or_else(|| lease::ended(id))
}

/// Cuts the power of the copy that has the lease, which nobody can make one to keep meanwhile.
pub(super) fn off(context: &Context, id: &str, lease: &str, out: &mut Output<'_>) -> Result<()> {
    let machine = leased(context, id, lease)?;
    // Such as a copy or an export of it: its user goes on with it, and the task ends the lease.
    if lease::is_ending(context, &machine) {
        return Err(Failure(format!("{id} is being worked on by a task of its user's, so it stays on.")));
    }
    let held = lease::hold(context, &machine.which(), lease)?;
    if status(context, &machine).state == State::Off {
        return stop_with(context, &machine, "force", &[], out, || false);
    }
    // The task holds it itself, as it goes on if this is ended.
    drop(held);
    let words = [lease::task_word(lease)];
    // Nor is such a task cut short that began just now.
    stop_with(context, &machine, "force", &words, out, || !lease::is_ending(context, &machine))
}

pub(super) fn duplicate(
    context: &Context,
    source: &Machine,
    wanted: Copy,
    wait: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    sweep_abandoned(context);
    let name = wanted.name.map_or_else(|| copy_name(source), str::to_owned);
    let lease = wanted.lease.map(|lease| match lease {
        NEW_LEASE => lease::new_lease(),
        lease => lease.to_owned(),
    });
    let plan = plan_duplicate(context, source, &name, wanted.throwaway)?;
    let plan = DuplicatePlan { delete_when_stopped: wanted.delete, lease: lease.clone(), ..plan };
    if let Err(why) = plan.check_goes_again(context) {
        return out.fail_with(Map::from_iter([("reason".to_owned(), json!(ELSEWHERE))]), why.0);
    }
    writeln!(out.progress(), "{}", plan.cost_text())?;
    let copy = &plan.copy;
    let before_ids: HashSet<String> = sorted_names(&context.paths.machines).into_iter().collect();
    let log_offset = context.paths.log_file().metadata().map_or(0, |meta| meta.len());
    let mut words = vec![name];
    if wanted.throwaway {
        words.push(THROWAWAY_WORD.to_owned());
    }
    if wanted.delete {
        words.push(DELETE_WORD.to_owned());
    }
    words.extend(lease.as_deref().map(lease::task_word));
    let Some(found) = run_task_with(context, source, DUPLICATE_TASK, &words, wait, out)? else {
        if out.is_json() {
            return out.write_json(&json!({
                "source_id": source.id,
                "source_name": source.name,
                "provisional_copy_id": copy.id,
                "copy_name": copy.name,
                "throwaway": copy.throwaway,
                "delete_when_stopped": wanted.delete,
                "lease": lease,
                "waited": false,
            }));
        }
        return Ok(writeln!(
            out.plain(),
            "Copying {} to {}. list shows it once it is made.",
            source.name,
            copy.name
        )?);
    };
    if !found.error.is_empty() {
        return Err(Failure(found.error));
    }
    let created = resolve_copy(context, source, copy, &before_ids, log_offset, lease.as_deref())?;
    if out.is_json() {
        return out.write_json(&json!({
            "source_id": source.id,
            "source_name": source.name,
            "copy_id": created.id,
            "copy_name": created.name,
            "throwaway": created.throwaway,
            "delete_when_stopped": wanted.delete,
            "lease": lease::of(context, &created)?,
            "waited": true,
        }));
    }
    writeln!(out.plain(), "{} is made, as {}.", created.name, created.id)?;
    if let Some(lease) = lease::of(context, &created)? {
        writeln!(out.plain(), "Its lease is {lease}.")?;
    }
    Ok(())
}

pub(super) fn export(
    context: &Context,
    machine: &Machine,
    file: &str,
    wait: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    let to = std::path::absolute(file)?;
    let plan = plan_export(context, machine, &to)?;
    writeln!(out.progress(), "{}", plan.cost_text())?;
    let words = [to.to_string_lossy().into_owned()];
    let Some(found) = run_task_with(context, machine, EXPORT_TASK, &words, wait, out)? else {
        if out.is_json() {
            return out.write_json(&json!({
                "id": machine.id,
                "name": machine.name,
                "file": to.display().to_string(),
                "waited": false,
            }));
        }
        return Ok(writeln!(
            out.plain(),
            "Exporting {} to {}. status shows how far it is.",
            machine.name,
            to.display()
        )?);
    };
    if !found.error.is_empty() {
        return Err(Failure(found.error));
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "file": to.display().to_string(),
            "waited": true,
        }));
    }
    Ok(writeln!(out.plain(), "{} is exported to {}.", machine.name, to.display())?)
}

/// In this process, as there's no machine yet for a task to be about.
pub(super) fn import(context: &Context, file: &str, name: Option<&str>, out: &mut Output<'_>) -> Result<()> {
    // A step that can't be printed costs a line of progress, and the import goes on.
    let made = {
        let mut progress = out.progress();
        crate::import::import(context, Path::new(file), name, &mut |step| {
            let _ = writeln!(progress, "{step}");
        })
    };
    let made = made?;
    for note in &made.notes {
        writeln!(out.progress(), "Note: {note}")?;
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": made.machine.id,
            "name": made.machine.name,
            "backend": made.machine.vmm_backend.as_str(),
            "file": file,
            "notes": made.notes,
        }));
    }
    let backend = match made.machine.vmm_backend {
        VmmBackend::Native => "the native backend",
        VmmBackend::Qemu | VmmBackend::Auto => "QEMU",
    };
    Ok(writeln!(out.plain(), "{} is made, as {}. It runs on {backend}.", made.machine.name, made.machine.id)?)
}

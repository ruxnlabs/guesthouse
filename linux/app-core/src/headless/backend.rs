//! What runs a machine: `set MACHINE backend native|qemu`, and `old-disk` for what a switch keeps. The work
//! is a task's, as it can take minutes and nothing else may happen to the machine meanwhile.

use super::json_out::{Output, non_empty};
use super::make::read_backend;
use super::run_task_with;
use crate::backend_offer::bitlocker_note;
use crate::backend_switch::{COPY_TASK, FORGET_TASK, INCOMPLETE, PUT_BACK_TASK, SWITCH_TASK};
use crate::context::Context;
use crate::disk_image::format::DiskFormat;
use crate::failure::{Failure, Result};
use crate::machine::{Machine, load};
use crate::native_limits::override_note;
use crate::old_disk::{NONE_KEPT, Setup, going_to, old_disk};
use crate::vmm_backend::VmmBackend;
use serde_json::{Map, Value, json};
use std::io::Write;

pub(super) const SETTING: &str = "backend";
const ASK_AGAIN: &str = "Run it again with --yes to go on.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OldDiskChange {
    Show,
    GoBack,
    Forget,
}

fn name_of(backend: VmmBackend) -> &'static str {
    if backend == VmmBackend::Native { "the native backend" } else { "QEMU" }
}

/// What a switch came to. The variable is one program's, so the switch itself never waits for it.
fn switched(name: &str, to: VmmBackend) -> String {
    match override_note(to) {
        Some(note) => format!("{name} is on {} now. {note}", name_of(to)),
        None => format!("{name} runs on {} from its next start.", name_of(to)),
    }
}

/// Runs the task to its end and says any note it left. A note and a failure come the same way, and `did` tells
/// them apart, from the machine before and after.
fn run(
    context: &Context,
    machine: &Machine,
    (action, words): (&str, &[&str]),
    did: impl Fn(&Machine, &Machine) -> bool,
    out: &mut Output<'_>,
) -> Result<(Machine, Option<String>)> {
    let before = load(context, &machine.id)?;
    let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
    let said = run_task_with(context, machine, action, &words, true, out)?.unwrap_or_default().error;
    let after = load(context, &machine.id)?;
    if said.starts_with(INCOMPLETE) || (!said.is_empty() && !did(&before, &after)) {
        return Err(Failure(said));
    }
    if !said.is_empty() {
        writeln!(out.progress(), "Note: {said}")?;
    }
    Ok((after, non_empty(&said).map(str::to_owned)))
}

pub(super) fn show(context: &Context, machine: &Machine, out: &mut Output<'_>) -> Result<()> {
    let mut plain = out.plain();
    writeln!(plain, "{} ({})", machine.vmm_backend.as_str(), DiskFormat::of_main(machine).word())?;
    if let Some(cost) = crate::snapshots::raw_cost(machine) {
        writeln!(plain, "{cost}")?;
    }
    say_kept(machine, context, &mut plain)
}

pub(super) fn set(
    context: &Context,
    machine: &Machine,
    word: &str,
    keep_old: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    super::change::must_be_off(context, machine)?;
    let to = read_backend(SETTING, word)?;
    let action = if keep_old { COPY_TASK } else { SWITCH_TASK };
    say_bitlocker(machine, &mut out.progress())?;
    let (after, note) = run(
        context,
        machine,
        (action, &[to.as_str()]),
        |before, after| before.vmm_backend != after.vmm_backend || before.disk != after.disk,
        out,
    )?;
    if after.vmm_backend != to {
        return Err(Failure(format!("{} was not switched. The log has more.", machine.name)));
    }
    if out.is_json() {
        return out.write_json(&json!({
            "id": machine.id,
            "name": machine.name,
            "setting": SETTING,
            "value": to.as_str(),
            "keep_old": keep_old,
            "note": note,
            "old_disks": kept_disks(context, &after),
        }));
    }
    let mut plain = out.plain();
    writeln!(plain, "{}", switched(&machine.name, to))?;
    if !keep_old {
        writeln!(plain, "The same disks stay in use. No copy was made.")?;
    }
    say_kept(&after, context, &mut plain)
}

/// The disks a switch kept, or `None` if there was no switch.
fn kept_disks(context: &Context, machine: &Machine) -> Option<Vec<String>> {
    old_disk(context, machine).map(|old| old.kept.disks().map(str::to_owned).collect())
}

/// Before the work, while the guest can still be started where it was to look for its key.
fn say_bitlocker(machine: &Machine, out: &mut dyn Write) -> Result<()> {
    Ok(bitlocker_note(machine).map_or(Ok(()), |note| writeln!(out, "{note}"))?)
}

/// What the machine keeps from before a switch, if it does.
pub(super) fn say_kept(machine: &Machine, context: &Context, out: &mut dyn Write) -> Result<()> {
    let Some(old) = old_disk(context, machine) else { return Ok(()) };
    writeln!(out, "Its disk from before stays: {}.", listed(&old.kept))?;
    Ok(writeln!(
        out,
        "If it doesn't start there, old-disk {0} go-back goes back to it. Once you don't need it any more, \
         old-disk {0} forget says which files you can delete.",
        machine.id
    )?)
}

fn listed(setup: &Setup) -> String {
    setup.disks().collect::<Vec<_>>().join(", ")
}

pub(super) fn old(
    context: &Context,
    machine: &Machine,
    change: OldDiskChange,
    yes: bool,
    out: &mut Output<'_>,
) -> Result<()> {
    let name = &machine.name;
    let old = old_disk(context, machine).ok_or_else(|| Failure::new(NONE_KEPT))?;
    // A going back that was cut short goes on to where it was going, and not back again.
    let to =
        going_to(context, machine).filter(|_| change == OldDiskChange::GoBack).unwrap_or(old.kept.clone());
    let disk_list: Vec<String> = to.disks().map(str::to_owned).collect();
    let (disks, runs) = (listed(&to), name_of(to.backend));
    match change {
        OldDiskChange::Show => {
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "backend": to.backend.as_str(),
                    "disks": disk_list,
                }));
            }
            Ok(writeln!(out.plain(), "{name} ran on {runs} before, and what it had there is kept: {disks}.")?)
        }
        OldDiskChange::GoBack if !yes => {
            let left_items = old.left_by_going_back(machine);
            let left = match left_items[..] {
                [] => String::new(),
                ref left => {
                    format!(
                        " It is then without {}, attached since, which stays where it is.",
                        left.join(", ")
                    )
                }
            };
            say_bitlocker(machine, &mut out.progress())?;
            let message = format!(
                "{name} goes back to {runs} and to {disks}, as they were before the switch. What was done on \
                 it since is not in there. It stays in {}, which is kept in its place.{left} {ASK_AGAIN}",
                machine.disk
            );
            let mut fields = Map::new();
            fields.insert("id".to_owned(), json!(machine.id));
            fields.insert("name".to_owned(), json!(name));
            fields.insert("backend".to_owned(), json!(to.backend.as_str()));
            fields.insert("disks".to_owned(), json!(disk_list));
            fields.insert("current_disk".to_owned(), json!(machine.disk));
            fields.insert("left_behind".to_owned(), json!(left_items));
            out.confirm(fields, message)
        }
        OldDiskChange::GoBack => {
            say_bitlocker(machine, &mut out.progress())?;
            let (after, note) =
                run(context, machine, (PUT_BACK_TASK, &[&to.disk]), |_, after| after.disk == to.disk, out)?;
            let kept_list = kept_disks(context, &after).unwrap_or_default();
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "backend": to.backend.as_str(),
                    "kept_disks": kept_list,
                    "note": note,
                }));
            }
            let mut plain = out.plain();
            writeln!(plain, "{name} is back on {runs}.")?;
            if let Some(note) = override_note(after.vmm_backend) {
                writeln!(plain, "{note}")?;
            }
            Ok(writeln!(plain, "What it had meanwhile is kept: {}.", kept_list.join(", "))?)
        }
        OldDiskChange::Forget => {
            let files = old.files(context, machine);
            let files_json: Vec<Value> =
                files.iter().map(|(file, gib)| json!({"path": file, "gib": gib})).collect();
            if !yes {
                if !out.is_json() {
                    let mut plain = out.plain();
                    writeln!(plain, "{name} would forget these, and can't go back to them then:")?;
                    for (file, gib) in &files {
                        writeln!(plain, "  {file} ({gib:.1} GiB)")?;
                    }
                }
                let message = format!(
                    "None of them is deleted: do that yourself once you don't need them. What is kept with them, \
                     the firmware settings, the TPM and the notes, goes. {ASK_AGAIN}"
                );
                let mut fields = Map::new();
                fields.insert("id".to_owned(), json!(machine.id));
                fields.insert("name".to_owned(), json!(name));
                fields.insert("files".to_owned(), Value::Array(files_json));
                return out.confirm(fields, message);
            }
            if !out.is_json() {
                let mut plain = out.plain();
                for (file, gib) in &files {
                    writeln!(plain, "  {file} ({gib:.1} GiB)")?;
                }
            }
            let asked = [machine.disk.as_str(), &old.kept.disk];
            let (_, note) = run(
                context,
                machine,
                (FORGET_TASK, &asked),
                |_, after| old_disk(context, after).is_none(),
                out,
            )?;
            if out.is_json() {
                return out.write_json(&json!({
                    "id": machine.id,
                    "name": name,
                    "forgotten": true,
                    "files": files_json,
                    "note": note,
                }));
            }
            Ok(writeln!(out.plain(), "{name} has forgotten them. They stay until you delete them.")?)
        }
    }
}

#[test]
fn a_switch_promises_no_start_that_the_environment_has_refused() {
    crate::testing::whatever_the_backend_override(|forced| {
        for to in [VmmBackend::Native, VmmBackend::Qemu] {
            let refused =
                forced.is_some_and(|forced| (forced == VmmBackend::Native) != (to == VmmBackend::Native));
            let text = switched("Work", to);
            assert_eq!(text.contains("Unset it first"), refused, "{text}");
            assert_eq!(text.contains("from its next start"), !refused, "{text}");
            let saved = Machine {
                vmm_backend: to,
                disk_format: Some(DiskFormat::Raw),
                ..Machine::new("work", "Work", "/d", "/v")
            };
            assert_eq!(crate::native_limits::disk_problem(&saved).is_some(), refused, "as a start would say");
        }
    });
}
